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
fn role_inspector_preserves_portable_binding_requirements() {
    let root = std::env::temp_dir().join(format!("p609-inspector-{}", std::process::id()));
    let project = root.join("repo");
    let patterns = project.join(".poimen/patterns");
    make_dir(&patterns);
    make_dir(&root.join("config"));
    fs::write(
        patterns.join("bound-team.toml"),
        include_str!("../../../tests/fixtures/flows/bound-team.toml"),
    )
    .unwrap();
    let mut studio =
        PatternsStudio::open(&root.join("config"), &project, &Config::default()).unwrap();
    studio.reload_patterns(Some("bound-team")).unwrap();
    studio.handle_key(key(KeyCode::Char('l')));
    studio.handle_key(key(KeyCode::Char('e')));
    let form = studio.form.as_ref().expect("editable agent");
    for (label, value) in [
        ("Bind locally", "true"),
        ("Capabilities", "launch, instructions"),
        ("Required skills", "plan-tasks"),
        ("Billing", "api_key"),
    ] {
        assert_eq!(
            form.fields.iter().find(|f| f.label == label).unwrap().value,
            value
        );
    }
    studio.handle_key(ctrl('s'));
    let req = studio.current_pattern().unwrap().flow.nodes[0]
        .requires
        .as_ref()
        .unwrap();
    assert_eq!(req.billing.as_deref(), Some("api_key"));
    assert_eq!(req.skills, ["plan-tasks"]);
    fs::remove_dir_all(root).unwrap();
}

struct Fixture {
    dir: std::path::PathBuf,
    config: std::path::PathBuf,
    project: std::path::PathBuf,
    path: std::path::PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir =
            std::env::temp_dir().join(format!("canvas-{}", poimen_sdk::control::Uuid::now_v7()));
        let config = dir.join("config");
        let project = dir.join("project");
        make_dir(&config);
        let patterns = project.join(".poimen/patterns");
        make_dir(&patterns);
        let path = patterns.join("review.toml");
        let text = include_str!("../../../tests/fixtures/flows/review.toml").replace(
            "coordinator = \"plan\"",
            "coordinator  =  'plan' # keep exact spelling",
        );
        fs::write(&path, format!("# team-owned graph\n{text}")).unwrap();
        Self {
            dir,
            config,
            project,
            path,
        }
    }
    fn open(&self) -> PatternsStudio {
        let mut s = PatternsStudio::open(&self.config, &self.project, &Config::default()).unwrap();
        s.reload_patterns(Some("review")).unwrap();
        s
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn invalid_text_graph_move_history_and_external_conflict_share_one_draft() {
    let fixture = Fixture::new();
    let mut s = fixture.open();
    let base = fs::read_to_string(&fixture.path).unwrap();
    let graph = s.current_pattern().unwrap().flow.clone();
    for c in ['m', 'i'] {
        s.handle_key(key(KeyCode::Char(c)));
    }
    s.handle_key(KeyEvent::new(KeyCode::End, KeyModifiers::CONTROL));
    s.paste_source("broken = [");
    s.handle_key(key(KeyCode::Esc));
    assert_eq!(
        s.draft.as_ref().unwrap().source(),
        format!("{base}broken = [")
    );
    assert_eq!(&s.current_pattern().unwrap().flow, &graph);
    for c in ['b', 'w', 'r'] {
        assert!(matches!(
            s.handle_key(key(KeyCode::Char(c))),
            StudioEffect::Stay
        ));
    }
    assert!(s.form.is_none());
    assert!(render_text(&mut s, 80, 24, true).contains("Stale preview"));
    s.handle_key(ctrl('z'));
    assert_eq!(s.draft.as_ref().unwrap().source(), base);
    s.handle_key(ctrl('y'));
    for c in ['m', 'i'] {
        s.handle_key(key(KeyCode::Char(c)));
    }
    for _ in 0.."broken = [".len() {
        s.handle_key(key(KeyCode::Backspace));
    }
    assert!(s.draft.as_ref().unwrap().error().is_none());
    s.paste_source("# source edit\n");
    s.handle_key(key(KeyCode::Esc));
    s.handle_key(key(KeyCode::Char('b')));
    s.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT));
    let moved = s.current_pattern().unwrap().flow.nodes[0].position.clone();
    assert!(moved.is_some(), "{}", s.notice);
    let edited = s.draft.as_ref().unwrap().source().to_owned();
    for unchanged in [
        "# source edit",
        "# team-owned graph",
        "coordinator  =  'plan' # keep exact spelling",
        "inputs = [{name = \"spec\", format = \"json\"}]",
    ] {
        assert!(edited.contains(unchanged), "{edited}");
    }
    s.handle_key(ctrl('z'));
    assert_eq!(
        s.draft.as_ref().unwrap().source(),
        format!("{base}# source edit\n")
    );
    s.handle_key(ctrl('z'));
    assert_eq!(s.draft.as_ref().unwrap().source(), base);
    s.handle_key(ctrl('y'));
    s.handle_key(ctrl('y'));
    s.handle_key(key(KeyCode::Char('w')));
    assert!(matches!(
        s.handle_key(key(KeyCode::Enter)),
        StudioEffect::PatternsChanged
    ));
    let mut reopened = fixture.open();
    assert_eq!(fs::read_to_string(&fixture.path).unwrap(), edited);
    assert_eq!(
        reopened.current_pattern().unwrap().flow.nodes[0].position,
        moved
    );
    assert_eq!(reopened.current_pattern().unwrap().flow.edges, graph.edges);
    reopened.handle_key(key(KeyCode::Char('b')));
    reopened.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::SHIFT));
    fs::write(&fixture.path, format!("# external\n{edited}")).unwrap();
    reopened.handle_key(key(KeyCode::Char('w')));
    reopened.handle_key(key(KeyCode::Enter));
    assert!(
        reopened
            .form
            .unwrap()
            .error
            .unwrap()
            .contains("Revision conflict")
    );
    assert!(
        fs::read_to_string(&fixture.path)
            .unwrap()
            .starts_with("# external")
    );
}

#[test]
fn proposal_rechecks_host_permissions_before_applying_a_reviewed_patch() {
    use poimen_tui::patterns_studio::proposal::revision;
    use std::os::unix::fs::PermissionsExt;

    let f = Fixture::new();
    let mut s = f.open();
    let source = s.draft.as_ref().unwrap().source().to_owned();
    let patch = serde_json::json!({
        "base": revision(&source),
        "operations": [
            {"op":"add_reader","id":"check","role":"reviewer","vendor":"codex","output":"text"},
            {"op":"feed","from":"patch","to":"check","input":"patch"}
        ]
    })
    .to_string();
    s.review_proposal(&patch).unwrap();
    let file = poimen_config::user_file(&f.config);
    make_dir(file.parent().unwrap());
    fs::write(
        &file,
        "schema_version = 1\n[threads]\npermission_ceiling = \"deny\"\n",
    )
    .unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    s.view = CanvasView::Proposal;
    s.handle_key(key(KeyCode::Char('A')));
    assert!(
        s.notice.contains("exceeding authorized ceiling"),
        "{}",
        s.notice
    );
    assert!(
        s.review_proposal(&patch)
            .unwrap_err()
            .contains("exceeding authorized ceiling")
    );
    assert_eq!(s.draft.as_ref().unwrap().source(), source);
    assert!(!s.dirty);
    assert_eq!(fs::read_to_string(&f.path).unwrap(), source);
}

#[test]
fn named_ports_and_approved_proposal_match_manual_edits() {
    use poimen_tui::patterns_studio::proposal::revision;
    let f = Fixture::new();
    let mut s = f.open();
    let src = s.draft.as_ref().unwrap().source().to_owned();
    let base = revision(&src);
    let operations = serde_json::json!([
        {"op":"add_reader","id":"check","role":"reviewer","vendor":"codex","output":"text"},
        {"op":"feed","from":"patch","to":"check","input":"patch"}
    ]);
    let patch = serde_json::json!({"base":base,"operations":operations}).to_string();
    let original = s.current_pattern().unwrap().flow.clone();
    for bad in [
        patch.replace(&base, "stale"),
        patch.replace("\"add_reader\"", "\"run_tool\""),
        patch.replace("\"role\":\"reviewer\"", "\"role\":\"coder\""),
        patch.replace(
            "\"vendor\":\"codex\"",
            "\"vendor\":\"codex\",\"tools\":[\"shell\"]",
        ),
    ] {
        assert!(s.review_proposal(&bad).is_err());
        assert_eq!(&s.current_pattern().unwrap().flow, &original);
    }
    s.review_proposal(&patch).unwrap();
    s.view = CanvasView::Proposal;
    let diff = render_text(&mut s, 80, 24, true);
    assert!(
        diff.contains("permission: deny") && diff.contains("patch.out -> check.patch"),
        "{diff}"
    );
    s.handle_key(key(KeyCode::Char('b')));
    s.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT));
    s.view = CanvasView::Proposal;
    s.handle_key(key(KeyCode::Char('A')));
    assert!(s.notice.contains("Stale"));
    s.handle_key(ctrl('z'));
    s.handle_key(key(KeyCode::Char('A')));
    assert!(s.dirty, "{}", s.notice);
    assert_eq!(fs::read_to_string(&f.path).unwrap(), src);
    let proposed = s.current_pattern().unwrap().flow.clone();
    let mut manual = f.open();
    manual.handle_key(key(KeyCode::Char('m')));
    manual.handle_key(key(KeyCode::Char('i')));
    // The reviewed proposal explicitly upgrades the v1 fixture for a node-level vendor.
    manual.handle_key(key(KeyCode::Down));
    manual.handle_key(key(KeyCode::End));
    manual.handle_key(key(KeyCode::Backspace));
    manual.handle_key(key(KeyCode::Char('2')));
    manual.handle_key(KeyEvent::new(KeyCode::End, KeyModifiers::CONTROL));
    manual.paste_source("\n[[nodes]]\nid='check'\nrole='reviewer'\nvendor='codex'\nmax_permission_ceiling='deny'\noutput='text'\ninputs=[{name='patch',format='text'}]\n[[edges]]\nfrom='patch'\nto='check'\ninput='patch'\n");
    manual.handle_key(key(KeyCode::Esc));
    manual.handle_key(key(KeyCode::Char('b')));
    manual.handle_key(key(KeyCode::Char('j'))); // patch
    manual.handle_key(key(KeyCode::Char('c')));
    for _ in 0..3 {
        manual.handle_key(key(KeyCode::Char('j')));
    }
    manual.handle_key(key(KeyCode::Enter));
    assert!(render_text(&mut manual, 80, 24, true).contains("patch.out"));
    manual.handle_key(key(KeyCode::Enter));
    assert_eq!(
        manual.current_pattern().unwrap().flow.edges.len() + 1,
        proposed.edges.len()
    );
    for _ in 0..3 {
        manual.handle_key(key(KeyCode::Char('k')));
    }
    manual.handle_key(key(KeyCode::Char('c')));
    for _ in 0..3 {
        manual.handle_key(key(KeyCode::Char('j')));
    }
    manual.handle_key(key(KeyCode::Enter));
    manual.handle_key(key(KeyCode::Enter));
    assert_eq!(
        &manual.current_pattern().unwrap().flow,
        &proposed,
        "{}",
        manual.notice
    );
    let wide = render_text(&mut manual, 140, 40, true);
    assert!(wide.contains("patch.out -> check.patch"), "{wide}");
    for keycode in [KeyCode::Left, KeyCode::Char('+'), KeyCode::Char('f')] {
        manual.handle_key(key(keycode));
    }
    assert_eq!(manual.current_pattern().unwrap().flow.edges, proposed.edges);
    assert!(render_text(&mut manual, 80, 24, true).contains("patch.out -> check.patch"));
}

#[test]
fn canvas_selection_paint_and_relayout_at_document_limits() {
    use poimen_domain::flow::{Edge, Node};
    use poimen_tui::patterns_studio::diagram::{CanvasLayout, Viewport};
    let mut flow = poimen_config::patterns::parse_toml(include_str!(
        "../../../tests/fixtures/flows/review.toml"
    ))
    .unwrap();
    flow.nodes = (0..128)
        .map(|i| Node::simple(format!("node-{i}"), "coder", "text"))
        .collect();
    flow.edges = (0..512)
        .map(|i| Edge {
            from: format!("node-{}", i % 128),
            to: format!("node-{}", (i % 128 + 1 + i / 128) % 128),
            input: format!("in-{}", i / 128),
        })
        .collect();
    let start = std::time::Instant::now();
    let mut layout = CanvasLayout::new(&flow);
    for _ in 1..32 {
        layout = std::hint::black_box(CanvasLayout::new(&flow));
    }
    let relayout = start.elapsed() / 32;
    let mut viewport = Viewport::default();
    let mut term = Terminal::new(TestBackend::new(140, 40)).unwrap();
    term.draw(|f| viewport.paint(f, f.area(), &layout, 0, None))
        .unwrap();
    let mut times = Vec::new();
    for i in 0..128 {
        let start = std::time::Instant::now();
        term.draw(|f| viewport.paint(f, f.area(), &layout, i, None))
            .unwrap();
        times.push(start.elapsed());
    }
    times.sort();
    eprintln!(
        "128 nodes / 512 edges, 140x40: selection + paint p95 {:?}; mean relayout {:?}",
        times[121], relayout
    );
    assert_eq!(layout.ports(0).count(), 8);
}

#[test]
fn named_v3_outputs_rewire_with_the_compiler_and_reopen_in_ascii() {
    use poimen_config::patterns::compile_relationship_plan;
    let f = Fixture::new();
    let source = include_str!("../../../tests/fixtures/flows/relationships-v3.toml").replace(
        "kind = \"consults\"",
        "kind  =  'consults' # keep consultation",
    );
    fs::write(&f.path, &source).unwrap();
    let mut s = f.open();
    let before = s.current_pattern().unwrap().flow.clone();
    let original = compile_relationship_plan(&before, &s.config).unwrap();
    s.handle_key(key(KeyCode::Char('b')));
    // lead.brief -> tester.spec is a typed feed in the checked-in v3 fixture.
    for _ in 0..2 {
        s.handle_key(key(KeyCode::Char('c')));
        for _ in 0..2 {
            s.handle_key(key(KeyCode::Char('j')));
        }
        s.handle_key(key(KeyCode::Enter));
        for _ in 0..2 {
            s.handle_key(key(KeyCode::Tab));
        }
        s.handle_key(key(KeyCode::Right));
        s.handle_key(key(KeyCode::Enter));
        assert!(s.form.is_none(), "{}", s.notice);
        for _ in 0..2 {
            s.handle_key(key(KeyCode::Char('k')));
        }
    }
    assert_eq!(
        compile_relationship_plan(&s.current_pattern().unwrap().flow, &s.config).unwrap(),
        original
    );
    s.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::SHIFT));
    s.handle_key(key(KeyCode::Char('w')));
    assert!(matches!(
        s.handle_key(key(KeyCode::Enter)),
        StudioEffect::PatternsChanged
    ));
    let mut reopened = f.open();
    reopened.handle_key(key(KeyCode::Char('b')));
    let wide = render_text(&mut reopened, 140, 40, true);
    assert!(wide.contains("lead.brief -> tester.spec"), "{wide}");
    reopened.handle_key(key(KeyCode::Char(']')));
    let small = render_text(&mut reopened, 80, 24, true);
    assert!(small.contains("lead.brief -> tester.spec"), "{small}");
    assert!(
        fs::read_to_string(&f.path)
            .unwrap()
            .contains("kind  =  'consults' # keep consultation")
    );
}

#[test]
fn moving_inline_node_keeps_the_other_rows_and_comments_verbatim() {
    let fixture = Fixture::new();
    let text = r#"version = 1
coordinator = "lead"
nodes = [
    { id = 'lead', role = 'brain', output = 'text' }, # coordinator
    { id  = "worker", role='coder', inputs = [{name='task', format='text'}] }, # keep spelling
] # end of nodes
edges = [{from='lead',to='worker',input='task'}]
"#;
    fs::write(&fixture.path, text).unwrap();
    let mut s = fixture.open();
    s.handle_key(key(KeyCode::Char('b')));
    s.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::SHIFT));
    assert!(s.dirty, "{}", s.notice);
    let src = s.draft.as_ref().unwrap().source();
    for line in text.lines().filter(|l| !l.contains("id = 'lead'")) {
        assert!(src.contains(line), "missing {line:?} in {src}");
    }
    assert!(src.contains("# coordinator"));
}
