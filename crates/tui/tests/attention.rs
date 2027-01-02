//! Unseen attention shared between clients (#71) and Global Attention Inbox (#643).
use poimen_config::{KeymapConfig, ThemeConfig, TuiConfig};
use poimen_domain::session::SessionId;
use poimen_domain::topology::{TabId, WorkspaceId};
use poimen_protocol::v2::Uuid;
use poimen_protocol::{PendingJoinInfo, StateInfo};
use poimen_tui::activity::{ActivityTracker, AgentActivity};
use poimen_tui::attention::{
    AttentionInbox, AttentionPriority, AttentionTarget, ChatAttentionSignal,
};
use poimen_tui::focus::FocusMode;
use poimen_tui::layout::{HitAction, OverlayMode, SessionSummary, ViewState, render_with_layout};
use poimen_tui::split::PaneLayout;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

fn waiting(t: &mut ActivityTracker, id: SessionId, focused: bool) -> AgentActivity {
    t.observe(id, &StateInfo::Running, None, true, focused, Instant::now())
}

#[test]
fn an_agent_that_starts_waiting_is_news_once() {
    let mut t = ActivityTracker::default();
    let id = SessionId::new(1);
    assert_eq!(waiting(&mut t, id, false), AgentActivity::Waiting);
    assert!(t.unseen_sessions().contains(&id));
    assert_eq!(t.take_entered(), [id]);
    // Still waiting is not new.
    waiting(&mut t, id, false);
    assert!(t.take_entered().is_empty());
    assert_eq!(t.next_attention_session(None), Some(id));
}

#[test]
fn a_look_from_another_client_clears_it_but_an_older_one_does_not() {
    let mut t = ActivityTracker::default();
    let id = SessionId::new(1);
    waiting(&mut t, id, false);
    // A look from long before it started waiting was at something else.
    assert!(!t.apply_seen(id, 1));
    assert!(t.unseen_sessions().contains(&id));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    // A look a moment before this client noticed counts: the other client noticed first.
    assert!(t.apply_seen(id, now - 1_000));
    assert!(t.unseen_sessions().is_empty());
    // This client did not look, so it tells the daemon nothing.
    assert!(t.take_seen_here().is_empty());
}

#[test]
fn looking_here_is_told_to_the_daemon_once() {
    let mut t = ActivityTracker::default();
    let (a, b) = (SessionId::new(1), SessionId::new(2));
    waiting(&mut t, a, false);
    waiting(&mut t, b, false);
    // Focusing a waiting terminal is a look, and so is jumping to it.
    waiting(&mut t, a, true);
    t.mark_seen(b);
    t.mark_seen(b);
    assert_eq!(t.take_seen_here(), [a, b]);
    assert!(t.take_seen_here().is_empty());
    assert_eq!(t.unseen_count(), 0);
    // A terminal that never needed attention is not reported as seen.
    t.mark_seen(SessionId::new(3));
    assert!(t.take_seen_here().is_empty());
}

fn make_session(id: u64, name: &str, activity: AgentActivity) -> SessionSummary {
    let w1 = WorkspaceId::new(1);
    let t1 = TabId::new(w1, id);
    SessionSummary {
        id: SessionId::new(id),
        state: StateInfo::Running,
        attached_clients: 0,
        child_pid: Some(1000 + id as u32),
        workspace: Some(w1),
        tab: Some(t1),
        pane_id: Some(format!("w1:p{id}")),
        memory_bytes: Some(16 * 1024 * 1024),
        agent_name: Some(name.to_string()),
        agent_role: Some("coder".to_string()),
        agent_provider: Some("codex".to_string()),
        names: Default::default(),
        mark: Some("Cx"),
        activity,
    }
}

#[test]
fn global_attention_inbox_orders_by_urgency_snoozes_and_autowakes_on_reentry() {
    let mut inbox = AttentionInbox::default();
    let mut sessions = vec![
        make_session(1, "worker-done", AgentActivity::Done),
        make_session(2, "worker-err", AgentActivity::Error),
        make_session(3, "worker-wait", AgentActivity::Waiting),
        make_session(4, "worker-busy", AgentActivity::Working),
    ];
    let unseen: BTreeSet<SessionId> = [SessionId::new(3)].into_iter().collect();
    let chat_req = Uuid::now_v7();
    let chat_thread = Uuid::now_v7();
    let chat_signals = vec![ChatAttentionSignal {
        workspace: "w1".into(),
        thread: chat_thread,
        request: chat_req,
        title: "Auth refactor".into(),
        summary: "Run cargo test".into(),
        is_permission: true,
    }];
    let pending_joins = vec![PendingJoinInfo {
        member: "node-abc123456789".into(),
        code: "9942".into(),
        age_secs: 15,
    }];

    inbox.rebuild(
        &sessions,
        &unseen,
        &chat_signals,
        Some(("w1", "Question: choose migration strategy")),
        &pending_joins,
    );

    let visible = inbox.visible_items();
    assert_eq!(visible.len(), 6);
    // Strict urgency order: ChatRequest < PtyWaiting < WorkOrError < DoneUnreviewed < NetworkPending
    assert_eq!(visible[0].priority, AttentionPriority::ChatRequest);
    assert_eq!(
        visible[0].target,
        AttentionTarget::ChatThread {
            workspace: "w1".into(),
            thread: chat_thread,
            is_permission: true,
        }
    );
    assert_eq!(visible[1].priority, AttentionPriority::PtyWaiting);
    assert_eq!(
        visible[1].target,
        AttentionTarget::PtySession(SessionId::new(3))
    );
    assert_eq!(visible[2].priority, AttentionPriority::WorkOrError);
    assert_eq!(visible[3].priority, AttentionPriority::WorkOrError);
    assert_eq!(visible[4].priority, AttentionPriority::DoneUnreviewed);
    assert_eq!(visible[5].priority, AttentionPriority::NetworkPending);
    assert_eq!(inbox.active_count(), 6);

    // Snooze the waiting PTY session (index 1).
    let (verb, _) = inbox.toggle_snooze(1).expect("snooze pty");
    assert_eq!(verb, "snoozed");
    assert_eq!(inbox.active_count(), 5);
    assert_eq!(inbox.snoozed_count(), 1);
    assert_eq!(inbox.visible_items().len(), 5);

    // Toggle show_snoozed reveals it again.
    inbox.toggle_show_snoozed();
    assert_eq!(inbox.visible_items().len(), 6);
    inbox.toggle_show_snoozed();

    // Auto-wake rule (02 §3.3): session 3 leaves Waiting -> Working, then re-enters Waiting.
    sessions[2].activity = AgentActivity::Working;
    inbox.rebuild(
        &sessions,
        &BTreeSet::new(),
        &chat_signals,
        None,
        &pending_joins,
    );
    sessions[2].activity = AgentActivity::Waiting;
    inbox.rebuild(&sessions, &unseen, &chat_signals, None, &pending_joins);
    assert_eq!(inbox.snoozed_count(), 0);
    assert!(
        inbox
            .visible_items()
            .iter()
            .any(|i| i.target == AttentionTarget::PtySession(SessionId::new(3)))
    );
}

#[test]
fn global_attention_inbox_renders_20_mixed_agents_with_trailing_status_at_80x24_ascii() {
    let mut sessions = Vec::new();
    let mut unseen = BTreeSet::new();
    for i in 1..=20u64 {
        let act = if i % 2 == 0 {
            AgentActivity::Waiting
        } else {
            AgentActivity::Done
        };
        sessions.push(make_session(i, &format!("agent-{i}"), act));
        if act == AgentActivity::Waiting {
            unseen.insert(SessionId::new(i));
        }
    }
    let chat_signals = vec![ChatAttentionSignal {
        workspace: "w1".into(),
        thread: Uuid::now_v7(),
        request: Uuid::now_v7(),
        title: "Lead \x1b[31mthread\x1b[0m".into(),
        summary: "Allow cargo test?".into(),
        is_permission: true,
    }];
    let mut inbox = AttentionInbox::default();
    inbox.rebuild(&sessions, &unseen, &chat_signals, None, &[]);
    assert_eq!(inbox.active_count(), 21);

    let mut state = ViewState {
        host_label: "local".into(),
        sessions,
        selected: 0,
        panes: PaneLayout::single(SessionId::new(1)),
        focus: FocusMode::Nav,
        prefix_armed: false,
        sidebar_open: true,
        screens: BTreeMap::new(),
        status_message: None,
        ascii_only: true,
        tui: TuiConfig::default(),
        theme: ThemeConfig::default(),
        keymap: KeymapConfig::default(),
        active_workspace: Some(WorkspaceId::new(1)),
        active_tab: Some(TabId::new(WorkspaceId::new(1), 1)),
        directory: Default::default(),
        tree_selected: 0,
        remote_tree: Default::default(),
        agent_offset: None,
        collapsed_workspaces: BTreeSet::new(),
        collapsed_tabs: BTreeSet::new(),
        unseen_attention: unseen,
        leader_seq: String::new(),
        command_input: String::new(),
        filter_input: String::new(),
        overlay: OverlayMode::Attention,
        overlay_selected: 0,
        role_rows: Vec::new(),
        skill_rows: Vec::new(),
        read_only_panes: BTreeSet::new(),
        change_groups: Vec::new(),
        selected_diff_lines: Vec::new(),
        changes: Default::default(),
        machine_rows: Vec::new(),
        fleet: Default::default(),
        pending: Vec::new(),
        pending_confirm: None,
        network: Default::default(),
        plugins: Default::default(),
        remote: Default::default(),
        pattern_rows: Vec::new(),
        work: Default::default(),
        catalog_lines: Vec::new(),
        catalog_pending: None,
        history: None,
        selection: None,
        attention: inbox,
        sidebar: Default::default(),
        summary: Default::default(),
    };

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

    assert!(rendered.is_ascii(), "{rendered}");
    assert!(
        rendered.contains("Attention Inbox (21 pending)"),
        "{rendered}"
    );
    assert!(rendered.contains("!21"), "{rendered}");
    // ANSI escapes stripped from title, trailing status on right (`waiting !`)
    assert!(rendered.contains("Lead thread"), "{rendered}");
    assert!(!rendered.contains("\x1b["), "{rendered}");
    assert!(rendered.contains("waiting !"), "{rendered}");
    assert!(rendered.contains("[Enter Open]"), "{rendered}");
    assert!(rendered.contains("[a Approve]"), "{rendered}");
    assert!(rendered.contains("[s Snooze]"), "{rendered}");
    // Clickable row and button hit-regions exist
    assert!(
        metrics
            .regions
            .iter()
            .any(|r| r.action == HitAction::SelectAttentionRow(0))
    );
    assert!(
        metrics
            .regions
            .iter()
            .any(|r| r.action == HitAction::AttentionSnooze)
    );

    // Also verify color mode renders cleanly.
    state.ascii_only = false;
    let backend = TestBackend::new(100, 28);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
        .draw(|f| {
            let _ = render_with_layout(f, &state);
        })
        .unwrap();
}
