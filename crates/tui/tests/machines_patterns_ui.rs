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
use poimen_tui::network::{self, Effect, Tab};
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

    for cmd in [":mesh", ":network"] {
        assert_eq!(parse_command(cmd).unwrap(), PaletteCommand::OpenNetwork);
    }
    assert!(parse_command(":mesh join secret").is_err());
    let mut r = InputRouter::default();
    r.focus = FocusMode::Nav;
    assert_eq!(r.handle_key(KeyCode::Char('N').into()), Action::OpenNetwork);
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

fn hosts() -> ViewState {
    let w1: WorkspaceId = "w1".parse().unwrap();
    let t1: TabId = "w1:t1".parse().unwrap();
    let s1 = SessionId::new(1);

    ViewState {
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
            activity: AgentActivity::Ongoing,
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
        changes: Default::default(),
        fleet: Default::default(),
        pending: Vec::new(),
        pending_confirm: None,
        network: Default::default(),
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
        history: None,
        selection: None,
        attention: Default::default(),
        sidebar: Default::default(),
        summary: Default::default(),
        pattern_rows: builtin_patterns().values().cloned().collect(),
    }
}

#[test]
fn renders_wireguard_machines_and_patterns_modals_at_80x24_and_140x40() {
    let mut state = hosts();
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
            "a review first",
        ] {
            assert!(out_w.contains(line), "{line} missing:\n{out_w}");
        }
        assert!(!out_w.contains("y approve"), "asked before `a`:\n{out_w}");
        network::key(&mut state, KeyCode::Char('a').into());
        let (_, out_c) = render_metrics(&state, w, h);
        assert!(
            out_c.contains("Approve ABCD-1234 for the ID above?"),
            "{out_c}"
        );
        assert!(out_c.contains("y approve") && out_c.contains("n cancel"));
        network::key(&mut state, KeyCode::Esc.into());
        assert!(state.pending_confirm.is_none());
        state.pending.clear();
        state.network.tab = Tab::Hosts;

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

#[test]
fn network_menu_and_forms_work_without_a_command_line() {
    use KeyCode::*;
    use poimen_config::mesh::MeshOption;
    use poimen_protocol::RequestBody;
    let mut state = hosts();
    let press = |s: &mut ViewState, key: KeyCode| network::key(s, key.into());
    press(&mut state, Tab);
    assert_eq!(state.network.tab, network::Tab::Network);
    for (w, h) in [(80, 24), (140, 40)] {
        let (metrics, screen) = render_metrics(&state, w, h);
        for text in [
            "Link settings",
            "Create network",
            "Join network",
            "Pair a machine",
            "Invite by ID",
            "My machine ID",
            "Run diagnostics",
            "View permissions",
            "Remote sidebar",
            "Tab section",
            "Esc close",
        ] {
            assert!(screen.contains(text), "{text} missing\n{screen}");
        }
        let join = metrics
            .regions
            .iter()
            .find(|r| r.action == HitAction::NetworkRow(2))
            .unwrap();
        assert_eq!(
            metrics.hit_test(join.rect.x + 3, join.rect.y),
            Some(HitAction::NetworkRow(2))
        );
        assert!(
            metrics
                .regions
                .iter()
                .any(|r| r.action == HitAction::NetworkTab(network::Tab::Settings))
        );
        assert!(
            !metrics
                .regions
                .iter()
                .any(|r| matches!(r.action, HitAction::AttachMachineIndex(_)))
        );
    }
    press(&mut state, Enter);
    assert_eq!(state.network.tab, network::Tab::Settings);
    let (_, screen) = render_metrics(&state, 80, 24);
    for text in [
        "Network link",
        "Relay URLs",
        "UDP port",
        "Bind address",
        "Advertise",
        "daemon restart",
    ] {
        assert!(screen.contains(text), "{screen}");
    }
    assert!(matches!(press(&mut state, Enter), Effect::Handled));
    assert!(matches!(
        press(&mut state, Char('y')),
        Effect::Save(MeshOption::Enabled(true))
    ));
    press(&mut state, Esc);
    state.overlay_selected = 2;
    press(&mut state, Enter);
    state.network.paste("99999");
    assert!(matches!(press(&mut state, Enter), Effect::Handled));
    assert!(render_metrics(&state, 80, 24).1.contains("65535"));
    network::key(&mut state, KeyEvent::new(Char('u'), KeyModifiers::CONTROL));
    state.network.paste("7845");
    assert!(matches!(
        press(&mut state, Enter),
        Effect::Save(MeshOption::Port(Some(7845)))
    ));
    press(&mut state, Esc);
    press(&mut state, Char('N'));
    state.overlay_selected = 1;
    assert!(matches!(press(&mut state, Enter), Effect::Handled));
    assert!(render_metrics(&state, 80, 24).1.contains("Enable the link"));
    state.network.role = Some("none".into());
    press(&mut state, Char('N'));
    assert_eq!(state.overlay_selected, 1);
    press(&mut state, Enter);
    for c in "MyNetq".chars() {
        press(&mut state, Char(c));
    }
    assert!(
        matches!(press(&mut state,Enter),Effect::Request(RequestBody::MeshCreate{network_id}) if network_id=="MyNetq")
    );
    press(&mut state, Esc);
    state.overlay_selected = 2;
    press(&mut state, Enter);
    let invitation = format!("poimen-invite-1:{}", "ab".repeat(1600));
    state.network.paste(&format!("{invitation}\n"));
    let (_, screen) = render_metrics(&state, 80, 24);
    assert!(
        screen.contains("invitation hidden") && !screen.contains("ababab"),
        "{screen}"
    );
    assert!(
        matches!(press(&mut state,Enter),Effect::Request(RequestBody::MeshJoin{invitation: text,wait_ms:120_000}) if text == invitation)
    );
    press(&mut state, Esc);
    state.network.role = Some("authority".into());
    press(&mut state, Char('N'));
    assert_eq!(state.overlay_selected, 3);
    assert!(matches!(
        press(&mut state, Enter),
        Effect::Request(RequestBody::MeshPair)
    ));
    state.overlay_selected = 4;
    press(&mut state, Enter);
    state.network.paste(&"a".repeat(64));
    assert!(
        matches!(press(&mut state,Enter),Effect::Request(RequestBody::MeshInvite{member}) if member=="a".repeat(64))
    );
}

#[test]
fn long_lists_keep_join_codes_visible_and_actions_on_the_selected_machine() {
    use poimen_protocol::{PendingJoinInfo, RequestBody};
    let mut state = hosts();
    state.machine_rows.resize(60, state.machine_rows[1].clone());
    for i in 0..50 {
        let id = format!("{i:012}{}", "a".repeat(52));
        state.fleet.rows.push(FleetRowInfo {
            id: id.clone(),
            state: "online".into(),
            transport: Some("direct".into()),
            rtt_ms: Some(9),
            age_secs: Some(4),
            sessions: None,
            mem_total_mib: None,
            mem_available_mib: None,
        });
        state.pending.push(PendingJoinInfo {
            member: id,
            code: format!("ABC-{i:04}"),
            age_secs: 12,
        });
    }
    state.overlay_selected = 59;
    let (metrics, screen) = render_metrics(&state, 80, 24);
    for text in [
        "Requests 50",
        "Peers 50",
        "WAITING TO JOIN",
        "ABC-0000",
        "a review first",
        "NETWORK (poimen mesh)",
        "direct",
        "60/60",
    ] {
        assert!(screen.contains(text), "{text} missing:\n{screen}");
    }
    assert!(
        metrics
            .regions
            .iter()
            .any(|r| r.action == HitAction::AttachMachineIndex(59))
    );
    state.network.tab = Tab::Peers;
    state.overlay_selected = 49;
    let (_, screen) = render_metrics(&state, 80, 24);
    assert!(
        screen.contains("000000000049") && screen.contains("50/50"),
        "{screen}"
    );
    let peer = state.fleet.rows[49].id.clone();
    network::key(&mut state, KeyCode::Char('x').into());
    state.fleet.rows.swap(48, 49);
    assert!(
        matches!(network::key(&mut state,KeyCode::Char('y').into()),Effect::Request(RequestBody::MeshRemove{member}) if member==peer)
    );
    network::key(&mut state, KeyCode::Esc.into());
    network::key(&mut state, KeyCode::Tab.into());
    assert_eq!(state.network.tab, Tab::Requests);
    assert_eq!(state.overlay_selected, 0);
    state.overlay_selected = 49;
    network::key(&mut state, KeyCode::Enter.into());
    let (_, screen) = render_metrics(&state, 80, 24);
    assert!(
        screen.contains("Approve ABC-0049 for the ID above?"),
        "{screen}"
    );
    state.pending.swap(48, 49);
    assert!(!matches!(
        network::key(&mut state, KeyCode::Char('y').into()),
        Effect::Answer(_, _)
    ));
    network::key(&mut state, KeyCode::Char('a').into());
    let expected = state.pending[49].selector();
    assert!(
        matches!(network::key(&mut state,KeyCode::Char('y').into()),Effect::Answer(who,true) if who == expected)
    );
}

#[test]
fn pairing_review_follows_the_full_id_and_code_or_cancels() {
    use KeyCode::*;
    use poimen_protocol::PendingJoinInfo;
    let mut state = hosts();
    state.network.tab = network::Tab::Requests;
    let key = |s: &mut ViewState, code: KeyCode| network::key(s, code.into());
    let first = PendingJoinInfo {
        member: format!("{}1", "a".repeat(63)),
        code: "123-456".into(),
        age_secs: 12,
    };
    // Both the short ID and the entire comparison code collide.
    let second = PendingJoinInfo {
        member: format!("{}2", "a".repeat(63)),
        ..first.clone()
    };
    network::replace_pending(&mut state, vec![first.clone(), second.clone()]);
    state.overlay_selected = 1;
    for cancel in [Char('n'), Esc] {
        key(&mut state, Enter);
        let (layout, screen) = render_metrics(&state, 80, 24);
        for text in [
            second.member.as_str(),
            "123-456",
            "independent channel",
            "Membership",
            "No new grants",
            "Existing grants",
            "grants ID",
            "grant (reads)",
            "terminals",
            "ssh (SSH)",
            "quota (execution)",
            "revoke ID",
            "remove ID",
            "y approve",
            "n cancel",
        ] {
            assert!(screen.contains(text), "missing {text}\n{screen}");
        }
        assert!(
            layout
                .regions
                .iter()
                .any(|region| region.action == HitAction::NetworkKey(Char('y')))
        );
        assert!(matches!(key(&mut state, cancel), Effect::Handled));
        assert!(!matches!(key(&mut state, Char('y')), Effect::Answer(..)));
    }
    key(&mut state, Char('a'));
    let mut older = second.clone();
    older.age_secs += 1;
    network::replace_pending(&mut state, vec![older.clone()]);
    assert_eq!(state.overlay_selected, 0);
    network::replace_pending(&mut state, vec![first.clone(), older]);
    assert_eq!(state.overlay_selected, 1);
    assert!(
        matches!(key(&mut state, Char('y')), Effect::Answer(who, true) if who == second.selector())
    );

    // A disappeared request cannot transfer consent to another ID with the same code,
    // or to the same machine asking under another invitation.
    for replacement in [
        vec![first],
        vec![PendingJoinInfo {
            code: "654-321".into(),
            ..second.clone()
        }],
        vec![],
    ] {
        network::replace_pending(&mut state, vec![second.clone()]);
        key(&mut state, Enter);
        network::replace_pending(&mut state, replacement);
        assert!(state.pending_confirm.is_none());
        assert!(!render_metrics(&state, 80, 24).1.contains("y approve"));
        network::replace_pending(&mut state, vec![second.clone()]);
        assert!(!matches!(key(&mut state, Char('y')), Effect::Answer(..)));
    }
    assert!(
        matches!(key(&mut state, Char('d')), Effect::Answer(who, false) if who == second.selector())
    );
}

#[test]
fn ssh_is_visible_and_reviews_direct_and_network_logins_before_connecting() {
    assert_eq!(parse_command(":ssh"), Ok(PaletteCommand::OpenSsh(None)));
    assert_eq!(
        parse_command(":ssh dev@box:2222"),
        Ok(PaletteCommand::OpenSsh(Some("dev@box:2222".into())))
    );
    assert!(parse_command(":ssh dev@box command").is_err());
    let press = |s: &mut ViewState, key: KeyCode| network::key(s, key.into());
    for (w, h) in [(80, 24), (140, 40)] {
        let mut state = hosts();
        state.ascii_only = w == 80;
        state.overlay = OverlayMode::None;
        let (metrics, screen) = render_metrics(&state, w, h);
        let x = screen.lines().next().unwrap().find("[SSH]").unwrap();
        assert_eq!(metrics.hit_test(x as u16 + 1, 0), Some(HitAction::OpenSsh));
        state.overlay = OverlayMode::Machines;
        let id = "b".repeat(64);
        state.fleet.rows.push(FleetRowInfo {
            id: id.clone(),
            state: "online".into(),
            transport: None,
            rtt_ms: None,
            age_secs: None,
            sessions: None,
            mem_total_mib: None,
            mem_available_mib: None,
        });
        press(&mut state, KeyCode::BackTab);
        assert_eq!(state.network.tab, Tab::Ssh);
        let (metrics, screen) = render_metrics(&state, w, h);
        for text in ["[SSH]", "New connection", "hetzner-wg", "via Poimen"] {
            assert!(screen.contains(text), "{text}\n{screen}");
        }
        assert_eq!(
            metrics
                .regions
                .iter()
                .filter(|r| matches!(r.action, HitAction::NetworkRow(_)))
                .count(),
            3
        );
        assert!(matches!(press(&mut state, KeyCode::Enter), Effect::Handled));
        state.network.paste("dev@host:2222\r\n");
        let (metrics, screen) = render_metrics(&state, w, h);
        assert!(
            screen.contains("dev@host:2222_") && screen.contains("Enter connect"),
            "{screen}"
        );
        assert!(
            metrics
                .regions
                .iter()
                .any(|r| r.action == HitAction::NetworkKey(KeyCode::Enter))
        );
        assert!(
            !metrics
                .regions
                .iter()
                .any(|r| matches!(r.action, HitAction::NetworkRow(_)))
        );
        assert!(matches!(press(&mut state, KeyCode::Enter), Effect::Ssh));
        press(&mut state, KeyCode::Esc);
        state.overlay_selected = 1;
        press(&mut state, KeyCode::Enter);
        let (_, screen) = render_metrics(&state, w, h);
        assert!(screen.contains("apolo@10.66.0.2:22_"), "{screen}");
        press(&mut state, KeyCode::Esc);
        state.overlay_selected = 2;
        press(&mut state, KeyCode::Enter);
        state.fleet.rows[0].id = "a".repeat(64);
        state.network.paste("ana\nother");
        let (_, screen) = render_metrics(&state, w, h);
        assert!(
            screen.contains(&id) && screen.contains("Paste one destination"),
            "{screen}"
        );
        press(&mut state, KeyCode::Esc);
        state.network.tab = Tab::Peers;
        state.overlay_selected = 0;
        press(&mut state, KeyCode::Char('s'));
        let (_, screen) = render_metrics(&state, w, h);
        assert!(
            screen.contains(&"a".repeat(64)) && screen.contains("SSH over Poimen"),
            "{screen}"
        );
    }
}

#[test]
fn clients_are_listed_in_80_columns_and_revoked_after_confirmation() {
    use KeyCode::*;
    use poimen_protocol::clients::{Grant, Right, State};
    let mut state = hosts();
    let endpoint = format!("{}{}", "c".repeat(12), "d".repeat(52));
    let grant = Grant {
        host: "h".repeat(64),
        id: poimen_protocol::v2::Uuid::now_v7(),
        endpoint: endpoint.clone(),
        workspace: "w1".into(),
        rights: vec![Right::Observe, Right::TerminalRead],
        state: State::Active,
        version: 2,
        expires_ms: u64::MAX,
    };
    state.network.clients = vec![grant.clone()];
    state.network.tab = network::Tab::Clients;
    state.overlay_selected = 0;
    let (_, screen) = render_metrics(&state, 80, 24);
    for text in [
        "[Clients 1]",
        "CLIENT",
        "cccccccccccc",
        "w1",
        "active",
        "observe,terminal_read",
        "x revoke",
    ] {
        assert!(screen.contains(text), "missing {text}\n{screen}");
    }
    assert!(
        !screen.contains(&endpoint),
        "the list shows a short ID\n{screen}"
    );
    let key = |s: &mut ViewState, code: KeyCode| network::key(s, code.into());
    // Nothing is revoked without a second, explicit answer.
    for cancel in [Char('n'), Esc] {
        assert!(matches!(key(&mut state, Char('x')), Effect::Handled));
        let (_, screen) = render_metrics(&state, 80, 24);
        for text in [
            "Take this client's access back",
            endpoint.as_str(),
            "y revoke",
            "n cancel",
        ] {
            assert!(screen.contains(text), "missing {text}\n{screen}");
        }
        assert!(matches!(key(&mut state, cancel), Effect::Handled));
        assert!(!matches!(key(&mut state, Char('y')), Effect::Revoke(..)));
    }
    key(&mut state, Char('x'));
    assert!(matches!(
        key(&mut state, Char('y')),
        Effect::Revoke(ws, id) if ws == "w1" && id == grant.id
    ));
    // An empty list says how to invite one.
    key(&mut state, Char('n'));
    state.network.clients.clear();
    let (_, screen) = render_metrics(&state, 80, 24);
    assert!(screen.contains("poimen client invite"), "{screen}");
}

#[test]
fn every_network_tab_fits_in_80_columns() {
    let state = hosts();
    let (_, screen) = render_metrics(&state, 80, 24);
    for tab in [
        "[Hosts]",
        "[Network]",
        "[Peers",
        "[Clients",
        "[Requests",
        "[Settings]",
        "[SSH]",
    ] {
        assert!(screen.contains(tab), "missing {tab}\n{screen}");
    }
}
