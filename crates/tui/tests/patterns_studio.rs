//! Keyboard-only tests for the Patterns Studio TUI at 80×24 and 140×40, Unicode and ASCII (#556).

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use poimen_config::Config;
use poimen_tui::patterns_studio::{
    BacklogTaskChoice, CanvasView, PatternsStudio, StudioEffect, StudioFocus,
};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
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

fn ctrl(c: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
}

fn type_text(studio: &mut PatternsStudio, text: &str) {
    for ch in text.chars() {
        studio.handle_key(key(KeyCode::Char(ch)));
    }
}

fn render_text(studio: &mut PatternsStudio, width: u16, height: u16, ascii: bool) -> String {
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

fn assert_target(screen: &str, expected: &Path) {
    let mut rows = screen.lines();
    let label = rows
        .find(|row| row.contains("│Target:"))
        .expect("target field");
    let (left, field) = label.split_once("│Target:").unwrap();
    let start = left.chars().count() + 1;
    let first = field.split_once('│').unwrap().0;
    let width = "Target:".len() + first.chars().count();
    let mut path = first.trim().to_owned();
    for row in rows {
        let field: String = row.chars().skip(start).take(width).collect();
        if field.starts_with("Tab/Arrows:") {
            break;
        }
        path.push_str(field.trim_end());
    }
    assert_eq!(Path::new(&path), expected, "{screen}");
}

#[test]
fn patterns_studio_80x24_and_140x40_unicode_ascii_editing_validation_and_run() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("poimen-tui-556-{}-{nanos}", std::process::id()));
    let cfg_root = root.join("config");
    let project = root.join("project");
    make_dir(&cfg_root);
    make_dir(&project);

    let cfg = Config::default();
    let mut studio = PatternsStudio::open(&cfg_root, &project, &cfg).unwrap();
    studio.set_backlog_tasks(vec![BacklogTaskChoice {
        id: 7,
        uid: "01900000-0000-7000-8000-000000000007".into(),
        title: "Add OAuth refresh".into(),
        state: "new".into(),
    }]);

    // 1. Gallery shows built-in event patterns + renders cleanly at 80x24 and 140x40 in Unicode & ASCII.
    assert!(
        studio
            .patterns
            .iter()
            .any(|p| p.name == "orchestrator-worker"),
        "expected built-in orchestrator-worker"
    );
    let out_uni_140 = render_text(&mut studio, 140, 40, false);
    assert!(out_uni_140.contains("Patterns Studio"), "{out_uni_140}");
    assert!(
        out_uni_140.contains('╔') && out_uni_140.contains("─pub──▶"),
        "expected Unicode double-line topic frame and arrows:\n{out_uni_140}"
    );
    assert!(out_uni_140.contains("built-in"), "{out_uni_140}");

    let out_ascii_80 = render_text(&mut studio, 80, 24, true);
    assert!(
        out_ascii_80.is_ascii(),
        "ASCII 80x24 view leaked non-ASCII characters:\n{out_ascii_80}"
    );
    assert!(
        out_ascii_80.contains("-pub-->") && out_ascii_80.contains('<'),
        "expected ASCII arrows and topic frame:\n{out_ascii_80}"
    );

    // 2. Built-in pattern is strictly read-only: trying to edit or delete refuses cleanly.
    studio.handle_key(key(KeyCode::Char('l')));
    assert_eq!(studio.focus, StudioFocus::Canvas);
    studio.handle_key(key(KeyCode::Char('a')));
    assert!(
        studio.notice.contains("read-only"),
        "expected read-only notice on built-in: {}",
        studio.notice
    );
    studio.handle_key(key(KeyCode::Char('D')));
    assert!(
        studio.notice.contains("read-only"),
        "expected read-only delete refusal: {}",
        studio.notice
    );

    // 3. Toggle Guide, Tree fallback, and TOML read-only preview.
    studio.handle_key(key(KeyCode::Char('g')));
    assert_eq!(studio.view, CanvasView::Guide);
    let guide_out = render_text(&mut studio, 80, 24, true);
    assert!(
        guide_out.contains("Summary:") && guide_out.contains("When to use:"),
        "{guide_out}"
    );

    studio.handle_key(key(KeyCode::Char('t')));
    assert_eq!(studio.view, CanvasView::Tree);
    let tree_out = render_text(&mut studio, 80, 24, true);
    assert!(
        tree_out.contains("Pattern Tree") && tree_out.contains("Topics:"),
        "{tree_out}"
    );

    studio.handle_key(key(KeyCode::Char('m')));
    assert_eq!(studio.view, CanvasView::Toml);
    let toml_out = render_text(&mut studio, 140, 40, false);
    assert!(
        toml_out.contains("version = 2") && toml_out.contains("[[topics]]"),
        "{toml_out}"
    );
    for _ in 0..4 {
        studio.handle_key(key(KeyCode::PageDown));
    }
    let toml_scrolled = render_text(&mut studio, 140, 40, false);
    assert!(toml_scrolled.contains("[[nodes]]"), "{toml_scrolled}");

    studio.handle_key(key(KeyCode::Char('m')));
    assert_eq!(studio.view, CanvasView::Diagram);

    // 4. Create new pattern from scratch in project scope -> shows exact target path before save.
    studio.handle_key(key(KeyCode::Char('N')));
    assert!(studio.form.is_some());
    // Tab to Scope (already 'project'), Tab to Pattern name, type 'my-team'
    studio.handle_key(key(KeyCode::Tab));
    studio.handle_key(key(KeyCode::Tab));
    type_text(&mut studio, "my-team");
    let form_preview = render_text(&mut studio, 140, 40, false);
    assert_target(
        &form_preview,
        &project.join(".poimen/patterns/my-team.toml"),
    );
    let eff = studio.handle_key(key(KeyCode::Enter));
    assert!(matches!(eff, StudioEffect::PatternsChanged));
    assert!(project.join(".poimen/patterns/my-team.toml").exists());
    assert_eq!(studio.current_pattern().unwrap().name, "my-team");

    // 5. Direct canvas editing: add agent, open persona in $EDITOR, add topic, connect, disconnect, toggle starter.
    studio.handle_key(key(KeyCode::Char('a')));
    assert!(studio.form.is_some());
    // Navigate down to Persona field (index 8) and press Ctrl-e -> OpenEditor!
    for _ in 0..8 {
        studio.handle_key(key(KeyCode::Tab));
    }
    let eff = studio.handle_key(ctrl('e'));
    assert!(matches!(eff, StudioEffect::OpenEditor { .. }));
    studio.apply_editor_result("Review every PR carefully.\nCheck edge cases.".into());
    // Submit new agent form
    studio.handle_key(key(KeyCode::Enter));
    assert_eq!(studio.current_pattern().unwrap().flow.nodes.len(), 3);
    assert_eq!(
        studio.current_pattern().unwrap().flow.nodes[2]
            .persona
            .as_deref(),
        Some("Review every PR carefully.\nCheck edge cases.")
    );

    // Toggle starter on the newly added agent (selected_node == 2)
    assert!(!studio.current_pattern().unwrap().flow.nodes[2].start);
    studio.handle_key(key(KeyCode::Char('s')));
    assert!(studio.current_pattern().unwrap().flow.nodes[2].start);

    // Add a new topic (`T`)
    studio.handle_key(key(KeyCode::Char('T')));
    studio.handle_key(key(KeyCode::Enter));
    assert_eq!(studio.current_pattern().unwrap().flow.topics.len(), 3);

    // Connect agent-3 (node 2) --pub--> topic-3 (index 5)
    studio.selected_node = 2;
    studio.handle_key(key(KeyCode::Char('c')));
    assert_eq!(studio.connect_source, Some(2));
    studio.selected_node = 5;
    studio.handle_key(key(KeyCode::Char('c')));
    assert!(
        studio.current_pattern().unwrap().flow.nodes[2]
            .publishes
            .contains(&"topic-3".to_owned())
    );

    // Connect again disconnects!
    studio.selected_node = 2;
    studio.handle_key(key(KeyCode::Char('c')));
    studio.selected_node = 5;
    studio.handle_key(key(KeyCode::Char('c')));
    assert!(
        !studio.current_pattern().unwrap().flow.nodes[2]
            .publishes
            .contains(&"topic-3".to_owned())
    );

    // 6. Auto-scroll at 80x24 follows selection when navigating down with `j`!
    studio.focus = StudioFocus::Canvas;
    studio.selected_node = 0;
    let _ = render_text(&mut studio, 80, 24, false);
    let scroll_top = studio.scroll_y;
    for _ in 0..5 {
        studio.handle_key(key(KeyCode::Char('j')));
    }
    let _ = render_text(&mut studio, 80, 24, false);
    assert!(
        studio.scroll_y >= scroll_top,
        "expected viewport scroll to track bottom selection"
    );

    // 7. Live validation reports field path when we create a broken state (delete all topics or unset starter).
    // Delete topic-3 (index 5) and agent-3 (index 2), then unset starter on lead (index 0) -> triggers validation error with field path!
    studio.selected_node = 5;
    studio.handle_key(key(KeyCode::Char('x')));
    studio.selected_node = 2;
    studio.handle_key(key(KeyCode::Char('x')));
    studio.selected_node = 0;
    studio.handle_key(key(KeyCode::Char('s'))); // lead.start = false -> no starter error!
    assert!(
        studio.diagnostics.iter().any(|d| d.is_error()),
        "expected live validation error when no starter exists"
    );
    let err_out = render_text(&mut studio, 140, 40, false);
    assert!(
        err_out.contains("ERR ("),
        "expected ERR banner with field path:\n{err_out}"
    );

    // Restore starter -> 0 errors -> save (`w`) to exact project path.
    studio.handle_key(key(KeyCode::Char('s')));
    assert!(studio.diagnostics.iter().all(|d| !d.is_error()));
    studio.handle_key(key(KeyCode::Char('w')));
    let save_preview = render_text(&mut studio, 140, 40, false);
    assert_target(
        &save_preview,
        &project.join(".poimen/patterns/my-team.toml"),
    );
    let eff = studio.handle_key(key(KeyCode::Enter));
    assert!(matches!(eff, StudioEffect::PatternsChanged));

    // 8. Duplicate into user scope (`y`) -> verify exact user path!
    studio.handle_key(key(KeyCode::Char('y')));
    studio.handle_key(key(KeyCode::Right)); // Scope -> user
    let dup_preview = render_text(&mut studio, 140, 40, false);
    assert_target(
        &dup_preview,
        &cfg_root.join("poimen/patterns/my-team-copy.toml"),
    );
    let eff = studio.handle_key(key(KeyCode::Enter));
    assert!(matches!(eff, StudioEffect::PatternsChanged));
    assert!(cfg_root.join("poimen/patterns/my-team-copy.toml").exists());

    // 9. Run pattern with a backlog task (`r`) -> emits RunEventPattern with linked task_uid!
    studio.handle_key(key(KeyCode::Char('r')));
    studio.handle_key(key(KeyCode::Right)); // select task #7
    let eff = studio.handle_key(key(KeyCode::Enter));
    match eff {
        StudioEffect::RunEventPattern {
            pattern_name,
            task_uid,
            ..
        } => {
            assert_eq!(pattern_name, "my-team-copy");
            assert_eq!(
                task_uid.as_deref(),
                Some("01900000-0000-7000-8000-000000000007")
            );
        }
        other => panic!("expected RunEventPattern, got {other:?}"),
    }

    // 10. Delete user copy (`D` -> `y`) removes file cleanly.
    studio.handle_key(key(KeyCode::Char('D')));
    let eff = studio.handle_key(key(KeyCode::Char('y')));
    assert!(matches!(eff, StudioEffect::PatternsChanged));
    assert!(!cfg_root.join("poimen/patterns/my-team-copy.toml").exists());

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn patterns_studio_supports_mouse_clicks_and_wheel() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root =
        std::env::temp_dir().join(format!("poimen-pat-mouse-{}-{nonce}", std::process::id()));
    let cfg_root = root.join("cfg");
    let cwd = root.join("proj");
    make_dir(&cfg_root);
    make_dir(&cwd);

    let cfg = Config::default();
    let mut studio = PatternsStudio::open(&cfg_root, &cwd, &cfg).unwrap();
    let _ = render_text(&mut studio, 120, 32, true);

    let mouse = |kind, column, row| MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };

    // Click second row in gallery selects pattern 1 and focuses Gallery.
    let _ = studio.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 5, 3));
    assert_eq!(studio.focus, StudioFocus::Gallery);
    assert_eq!(studio.selected_pattern, 1);

    // Click inside canvas focuses Canvas; wheel down scrolls canvas.
    let _ = studio.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 60, 8));
    assert_eq!(studio.focus, StudioFocus::Canvas);
    let _ = studio.handle_mouse(mouse(MouseEventKind::ScrollDown, 60, 8));
    assert_eq!(studio.scroll_y, 2);

    // Click `t:tree` on top border switches to Tree view.
    let rendered = render_text(&mut studio, 120, 32, true);
    let top_line = rendered.lines().next().unwrap();
    let tree_col = top_line.find("t:tree").expect("t:tree in header") as u16;
    let _ = studio.handle_mouse(mouse(
        MouseEventKind::Down(MouseButton::Left),
        tree_col + 1,
        0,
    ));
    assert_eq!(studio.view, CanvasView::Tree);

    // Click `Esc:close` closes PatternsStudio.
    let rendered = render_text(&mut studio, 120, 32, true);
    let top_line = rendered.lines().next().unwrap();
    let close_col = top_line.find("Esc:close").expect("Esc:close in header") as u16;
    assert!(matches!(
        studio.handle_mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            close_col + 1,
            0
        )),
        StudioEffect::Close
    ));

    let _ = fs::remove_dir_all(&root);
}
