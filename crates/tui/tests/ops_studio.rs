//! Keyboard-only tests for Tasks (list + board), Runs (live diagram + confirmed controls),
//! and Events (topics, live messages, group lag, replay, filter, publish note) at 80×24 & 140×40 (#558).

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use poimen_config::Config;
use poimen_domain::topology::WorkspaceId;
use poimen_protocol::RequestBody;
use poimen_protocol::coordination::{EventRunAction, TaskAction, TopicAction};
use poimen_tui::commands::{PaletteCommand, parse_command};
use poimen_tui::focus::{Action, FocusMode, InputRouter};
use poimen_tui::ops_studio::{OpsEffect, OpsStudio, OpsTab, TasksLayout};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::json;
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

fn make_dir(p: &Path) {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(p)
        .unwrap();
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn type_text(studio: &mut OpsStudio, s: &str) {
    for ch in s.chars() {
        studio.handle_key(key(KeyCode::Char(ch)));
    }
}

fn render_text(studio: &OpsStudio, width: u16, height: u16, ascii: bool) -> String {
    let backend = TestBackend::new(width, height);
    let mut term = Terminal::new(backend).unwrap();
    term.draw(|f| studio.render(f, f.area(), ascii)).unwrap();
    let buf = term.backend().buffer();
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
fn parses_backlog_runs_events_commands_and_nav_shortcuts() {
    assert_eq!(
        parse_command(":backlog").unwrap(),
        PaletteCommand::OpenBacklogOverlay
    );
    assert_eq!(
        parse_command(":runs").unwrap(),
        PaletteCommand::OpenRunsOverlay
    );
    assert_eq!(
        parse_command(":events").unwrap(),
        PaletteCommand::OpenEventsOverlay
    );
    let mut r = InputRouter::default();
    r.focus = FocusMode::Nav;
    assert_eq!(
        r.handle_key(key(KeyCode::Char('B'))),
        Action::OpenBacklogOverlay
    );
    assert_eq!(
        r.handle_key(key(KeyCode::Char('U'))),
        Action::OpenRunsOverlay
    );
    assert_eq!(
        r.handle_key(key(KeyCode::Char('E'))),
        Action::OpenEventsOverlay
    );
}

#[test]
fn ops_studio_tasks_runs_live_diagram_and_events_at_80x24_and_140x40() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("poimen-tui-558-{}-{nanos}", std::process::id()));
    let cfg_root = root.join("config");
    let project = root.join("project");
    make_dir(&cfg_root);
    make_dir(&project);

    let ws: WorkspaceId = "w1".parse().unwrap();
    let cfg = Config::default();
    let mut ops = OpsStudio::open(OpsTab::Tasks, ws, &cfg_root, &project, &cfg);

    let task1 = json!({
        "id": 1,
        "uid": "01900000-0000-7000-8000-000000000001",
        "title": "Add OAuth refresh",
        "spec": "Rotate tokens cleanly",
        "state": "new",
        "untrusted_source": false,
        "criteria": [{"text": "Tests pass", "checked": true}],
        "subtasks": [{"id": 1, "title": "Write handler", "done": false}],
        "prs": ["https://github.com/acme/demo/pull/42"]
    });
    let task2 = json!({
        "id": 2,
        "uid": "01900000-0000-7000-8000-000000000002",
        "title": "Fix parser crash",
        "spec": "Untrusted issue text",
        "state": "blocked",
        "reason": "missing schema",
        "untrusted_source": true,
        "issue_url": "https://github.com/acme/demo/issues/9"
    });
    ops.set_tasks(vec![task1.clone(), task2], task1);

    // 1. Tasks list & board view at 80x24 ASCII and 140x40 Unicode.
    let list_80 = render_text(&ops, 80, 24, true);
    assert!(
        list_80.is_ascii(),
        "80x24 Tasks list ASCII leak:\n{list_80}"
    );
    assert!(
        list_80.contains("Add OAuth refresh") && list_80.contains("Tests pass"),
        "{list_80}"
    );

    ops.handle_key(key(KeyCode::Char('b')));
    assert_eq!(ops.tasks_layout, TasksLayout::Board);
    let board_140 = render_text(&ops, 140, 40, false);
    assert!(
        board_140.contains("New (1)") && board_140.contains("Blocked (1)"),
        "{board_140}"
    );
    ops.handle_key(key(KeyCode::Char('b')));
    assert_eq!(ops.tasks_layout, TasksLayout::List);

    // 2. Create task, import issue, archive with confirmation, run with pattern (diagram preview!), run with single agent.
    ops.handle_key(key(KeyCode::Char('n')));
    type_text(&mut ops, "Ship metrics");
    match ops.handle_key(key(KeyCode::Enter)) {
        OpsEffect::DaemonRequest(req) => match *req {
            RequestBody::Backlog { action, .. } => match *action {
                TaskAction::Create { title, .. } => assert_eq!(title, "Ship metrics"),
                other => panic!("expected Create, got {other:?}"),
            },
            other => panic!("expected Backlog, got {other:?}"),
        },
        other => panic!("expected DaemonRequest, got {other:?}"),
    }

    ops.handle_key(key(KeyCode::Char('i')));
    type_text(&mut ops, "https://github.com/acme/demo/issues/77");
    match ops.handle_key(key(KeyCode::Enter)) {
        OpsEffect::DaemonRequest(req) => match *req {
            RequestBody::Backlog { action, .. } => match *action {
                TaskAction::Import { issue_url } => {
                    assert_eq!(issue_url, "https://github.com/acme/demo/issues/77");
                }
                other => panic!("expected Import, got {other:?}"),
            },
            other => panic!("expected Backlog, got {other:?}"),
        },
        other => panic!("expected DaemonRequest, got {other:?}"),
    }

    ops.handle_key(key(KeyCode::Char('a')));
    match ops.handle_key(key(KeyCode::Char('y'))) {
        OpsEffect::DaemonRequest(req) => match *req {
            RequestBody::Backlog { action, .. } => match *action {
                TaskAction::Archive { archived, .. } => assert!(archived),
                other => panic!("expected Archive, got {other:?}"),
            },
            other => panic!("expected Backlog, got {other:?}"),
        },
        other => panic!("expected DaemonRequest, got {other:?}"),
    }

    // Run task with pattern -> renders live diagram preview inside modal!
    ops.handle_key(key(KeyCode::Char('p')));
    let preview_140 = render_text(&ops, 140, 40, false);
    assert!(
        preview_140.contains("Diagram Preview") && preview_140.contains('╔'),
        "expected live pattern diagram preview:\n{preview_140}"
    );
    match ops.handle_key(key(KeyCode::Enter)) {
        OpsEffect::RunPatternForTask { task_uid, .. } => {
            assert_eq!(task_uid, "01900000-0000-7000-8000-000000000001");
        }
        other => panic!("expected RunPatternForTask, got {other:?}"),
    }

    // Run task with single agent (includes `+ nuevo rol…`)
    ops.handle_key(key(KeyCode::Char('s')));
    match ops.handle_key(key(KeyCode::Enter)) {
        OpsEffect::RunAgentForTask { role, task_prompt } => {
            assert!(!role.is_empty());
            assert!(task_prompt.contains("Add OAuth refresh"));
        }
        other => panic!("expected RunAgentForTask, got {other:?}"),
    }

    // 3. Runs tab: state & reason, live pattern diagram with per-node status, pause/resume/stop confirmation.
    ops.handle_key(key(KeyCode::Char('2')));
    assert_eq!(ops.tab, OpsTab::Runs);
    let run_uid = "01900000-0000-7000-8000-0000000000aa";
    let run_row = json!({
        "run_uid": run_uid,
        "pattern_name": "orchestrator-worker",
        "state": "stalled",
        "reason": "waiting on API review"
    });
    let run_detail = json!({
        "run_uid": run_uid,
        "pattern": "orchestrator-worker",
        "state": "stalled",
        "reason": "waiting on API review",
        "agents": [
            {"node_id": "orchestrator", "role": "brain", "consumer_group": "orchestrator", "pane": "w1:p1", "blocked_reason": null},
            {"node_id": "worker", "role": "coder", "consumer_group": "workers", "pane": "w1:p2", "blocked_reason": "waiting on API review"}
        ]
    });
    ops.set_runs(vec![run_row], run_detail);

    let runs_140 = render_text(&ops, 140, 40, false);
    assert!(
        runs_140.contains("stalled")
            && runs_140.contains("waiting on API review")
            && runs_140.contains("[blocked]")
            && runs_140.contains('╔'),
        "expected live run diagram with node state & reason:\n{runs_140}"
    );
    let runs_80_ascii = render_text(&ops, 80, 24, true);
    assert!(
        runs_80_ascii.is_ascii(),
        "Runs 80x24 ASCII leak:\n{runs_80_ascii}"
    );

    // Pause, Resume, Stop all require explicit confirmation!
    for (k, expected_op) in [('p', "pause"), ('r', "resume"), ('x', "stop")] {
        assert!(matches!(
            ops.handle_key(key(KeyCode::Char(k))),
            OpsEffect::Stay
        ));
        let confirm_out = render_text(&ops, 80, 24, true);
        assert!(confirm_out.contains("Confirm"), "{confirm_out}");
        match ops.handle_key(key(KeyCode::Char('y'))) {
            OpsEffect::DaemonRequest(req) => match *req {
                RequestBody::EventRun { action } => match (expected_op, action) {
                    ("pause", EventRunAction::Pause { .. })
                    | ("resume", EventRunAction::Resume { .. })
                    | ("stop", EventRunAction::Stop { .. }) => {}
                    other => panic!("unexpected run action {other:?}"),
                },
                other => panic!("expected EventRun, got {other:?}"),
            },
            other => panic!("expected DaemonRequest, got {other:?}"),
        }
    }

    // 4. Events tab: run topics, live messages, group lag, replay, filter, and publish note.
    ops.handle_key(key(KeyCode::Enter)); // jumps from Runs -> Events filtered to run_uid
    assert_eq!(ops.tab, OpsTab::Events);
    assert_eq!(ops.events_run_filter.as_deref(), Some(run_uid));

    ops.set_events(
        vec![json!({"topic": "work", "run_uid": run_uid, "partition_count": 2, "messages_count": 3})],
        vec![
            json!({"partition": 0, "offset": 1, "sender": "orchestrator", "payload": "build auth"}),
            json!({"partition": 1, "offset": 2, "sender": "worker-1", "payload": "tests passing"}),
        ],
        vec![json!({"consumer_group": "workers", "total_lag": 1, "members": ["worker-1", "worker-2"]})],
    );
    let ev_140 = render_text(&ops, 140, 40, false);
    assert!(
        ev_140.contains("group=workers lag=1")
            && ev_140.contains("build auth")
            && ev_140.contains("tests passing"),
        "{ev_140}"
    );
    let ev_80_ascii = render_text(&ops, 80, 24, true);
    assert!(
        ev_80_ascii.is_ascii(),
        "Events 80x24 ASCII leak:\n{ev_80_ascii}"
    );

    // Filter messages (`/`)
    ops.handle_key(key(KeyCode::Char('/')));
    type_text(&mut ops, "auth");
    let _ = ops.handle_key(key(KeyCode::Enter));
    let filtered_ev = render_text(&ops, 140, 40, false);
    assert!(filtered_ev.contains("build auth") && !filtered_ev.contains("tests passing"));

    // Clear filter (`c`) and Replay from offset (`R`)
    let _ = ops.handle_key(key(KeyCode::Char('c')));
    ops.handle_key(key(KeyCode::Char('R')));
    type_text(&mut ops, "1");
    let _ = ops.handle_key(key(KeyCode::Enter));
    assert_eq!(ops.replay_from_offset, Some(1));
    let replay_out = render_text(&ops, 140, 40, false);
    assert!(replay_out.contains("REPLAY from offset 1"), "{replay_out}");

    // Publish note (`n`)
    ops.handle_key(key(KeyCode::Char('n')));
    type_text(&mut ops, "please prioritize login");
    match ops.handle_key(key(KeyCode::Enter)) {
        OpsEffect::DaemonRequest(req) => match *req {
            RequestBody::Topic { action } => match action {
                TopicAction::Publish { topic, payload, .. } => {
                    assert_eq!(topic, "work");
                    assert_eq!(payload, "please prioritize login");
                }
                other => panic!("expected Publish, got {other:?}"),
            },
            other => panic!("expected Topic, got {other:?}"),
        },
        other => panic!("expected DaemonRequest, got {other:?}"),
    }

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn ops_studio_supports_mouse_clicks_and_wheel_across_tabs_and_board() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root =
        std::env::temp_dir().join(format!("poimen-ops-mouse-{}-{nonce}", std::process::id()));
    let cfg_root = root.join("cfg");
    let cwd = root.join("proj");
    make_dir(&cfg_root);
    make_dir(&cwd);

    let cfg = Config::default();
    let ws: WorkspaceId = "w1".parse().unwrap();
    let mut ops = OpsStudio::open(OpsTab::Tasks, ws, &cfg_root, &cwd, &cfg);
    ops.set_tasks(
        vec![
            json!({"id": 1, "uid": "u1", "title": "First", "state": "new"}),
            json!({"id": 2, "uid": "u2", "title": "Second", "state": "in_run"}),
        ],
        serde_json::Value::Null,
    );
    ops.set_runs(
        vec![
            json!({"run_uid": "r1", "pattern_name": "p1", "state": "running"}),
            json!({"run_uid": "r2", "pattern_name": "p2", "state": "done"}),
        ],
        serde_json::Value::Null,
    );

    let _ = render_text(&ops, 120, 32, true);
    let mouse = |kind, column, row| MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };

    // Wheel down selects second task.
    assert!(matches!(
        ops.handle_mouse(mouse(MouseEventKind::ScrollDown, 5, 5)),
        OpsEffect::Refresh
    ));
    assert_eq!(ops.selected_task, 1);

    // Clicking first task row selects task 0.
    assert!(matches!(
        ops.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 5, 2)),
        OpsEffect::Refresh
    ));
    assert_eq!(ops.selected_task, 0);

    // Switch to board and click column 1 ("In Run") selects column 1.
    ops.handle_key(key(KeyCode::Char('b')));
    let _ = render_text(&ops, 120, 32, true);
    let _ = ops.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 35, 3));
    assert_eq!(ops.board_col, 1);

    // Clicking `2:Runs` in the top border switches to Runs tab.
    let rendered = render_text(&ops, 120, 32, true);
    let top_line = rendered.lines().next().unwrap();
    let runs_col = top_line.find("2:Runs").expect("2:Runs in header") as u16;
    assert!(matches!(
        ops.handle_mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            runs_col + 1,
            0
        )),
        OpsEffect::Refresh
    ));
    assert_eq!(ops.tab, OpsTab::Runs);

    // Clicking `Esc:close` closes OpsStudio.
    let rendered = render_text(&ops, 120, 32, true);
    let top_line = rendered.lines().next().unwrap();
    let close_col = top_line.find("Esc:close").expect("Esc:close in header") as u16;
    assert!(matches!(
        ops.handle_mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            close_col + 1,
            0
        )),
        OpsEffect::Close
    ));

    let _ = fs::remove_dir_all(&root);
}
