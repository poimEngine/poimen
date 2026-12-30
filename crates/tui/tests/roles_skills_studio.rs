//! Keyboard-only tests for Roles & Skills Studio + per-agent skill picker at 80×24 and 140×40 (#557).

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use poimen_config::Config;
use poimen_tui::patterns_studio::{PatternsStudio, StudioEffect};
use poimen_tui::roles_skills_studio::{
    LiveAgentRef, RolesSkillsEffect, RolesSkillsStudio, StudioTab,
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

fn type_text(studio: &mut RolesSkillsStudio, s: &str) {
    for ch in s.chars() {
        studio.handle_key(key(KeyCode::Char(ch)));
    }
}

fn render_text(studio: &RolesSkillsStudio, width: u16, height: u16, ascii: bool) -> String {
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
fn roles_skills_studio_80x24_140x40_create_role_inline_edit_skills_and_spawn_picker() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("poimen-tui-557-{}-{nanos}", std::process::id()));
    let cfg_root = root.join("config");
    let project = root.join("project");
    make_dir(&cfg_root);
    make_dir(&project);
    make_dir(&project.join(".poimen"));

    let cfg = Config::default();
    let live = vec![LiveAgentRef {
        name: "dev-1".into(),
        role: "coder".into(),
    }];

    // 1. Roles tab shows `+ nuevo rol…`, live agent & pattern usage impact, renders cleanly at 80x24 ASCII & 140x40 Unicode.
    let mut studio =
        RolesSkillsStudio::open(StudioTab::Roles, &cfg_root, &project, &cfg, live.clone()).unwrap();
    let out_80_ascii = render_text(&studio, 80, 24, true);
    assert!(out_80_ascii.is_ascii(), "ASCII leak:\n{out_80_ascii}");
    assert!(out_80_ascii.contains("+ nuevo rol"), "{out_80_ascii}");
    let out_140_uni = render_text(&studio, 140, 40, false);
    assert!(out_140_uni.contains("Live agents:"), "{out_140_uni}");
    assert!(out_140_uni.contains("Patterns:"), "{out_140_uni}");

    // 2. Edit `coder` role -> pre-save impact mentions `dev-1` and patterns; saving notifies `dev-1` & `next_start` (#550).
    let coder_idx = studio.roles.iter().position(|r| r == "coder").unwrap();
    studio.selected_role = coder_idx;
    studio.handle_key(key(KeyCode::Char('e')));
    let modal_out = render_text(&studio, 140, 40, false);
    assert!(
        modal_out.contains("Impact:") && modal_out.contains("dev-1"),
        "expected pre-save live agent impact:\n{modal_out}"
    );
    // Navigate to Prompt field (index 10) and trigger $EDITOR
    while studio.handle_key(ctrl('e')) == RolesSkillsEffect::Stay {
        studio.handle_key(key(KeyCode::Tab));
    }
    studio.apply_editor_result("Updated coder instructions via editor.".into());
    let eff = studio.handle_key(key(KeyCode::Enter));
    assert_eq!(eff, RolesSkillsEffect::ConfigChanged);
    assert!(
        studio.notice.contains("dev-1") && studio.notice.contains("next_start"),
        "expected #550 next_start notice listing live agent, got: {}",
        studio.notice
    );

    // 3. Project scope cannot widen permissions (e.g. raising `reviewer` from ask -> full in project fails cleanly!).
    let rev_idx = studio.roles.iter().position(|r| r == "reviewer").unwrap();
    studio.selected_role = rev_idx;
    studio.handle_key(key(KeyCode::Char('e')));
    // Field 0 is Scope -> switch to `project`
    studio.handle_key(key(KeyCode::BackTab)); // 2 -> 1
    studio.handle_key(key(KeyCode::BackTab)); // 1 -> 0 (Scope)
    studio.handle_key(key(KeyCode::Right)); // user -> project
    // Tab 7 times to Ceiling (field 7) and cycle to `full`
    for _ in 0..7 {
        studio.handle_key(key(KeyCode::Tab));
    }
    studio.handle_key(key(KeyCode::Right)); // edit -> full (or ask -> edit -> full)
    studio.handle_key(key(KeyCode::Right));
    let eff = studio.handle_key(key(KeyCode::Enter));
    assert_eq!(
        eff,
        RolesSkillsEffect::Stay,
        "project widening reviewer ceiling must be rejected"
    );
    let err_modal = render_text(&studio, 140, 40, false);
    assert!(
        err_modal.contains("Error:"),
        "expected permission widening rejection in modal:\n{err_modal}"
    );
    studio.handle_key(key(KeyCode::Esc));

    // 4. `+ nuevo rol…` modal opened from PatternsStudio returns with the newly created role selected!
    let mut pat_studio = PatternsStudio::open(&cfg_root, &project, &cfg).unwrap();
    // Create a scratch project pattern so agent form is editable.
    pat_studio.handle_key(key(KeyCode::Char('N')));
    pat_studio.handle_key(key(KeyCode::Tab));
    pat_studio.handle_key(key(KeyCode::Tab));
    for ch in "role-hook".chars() {
        pat_studio.handle_key(key(KeyCode::Char(ch)));
    }
    pat_studio.handle_key(key(KeyCode::Enter));
    pat_studio.handle_key(key(KeyCode::Char('a'))); // open add-agent form
    pat_studio.handle_key(key(KeyCode::Tab)); // move to Role field
    // Cycle Role until `+ nuevo rol…`, then press Enter -> RequestNewRole!
    for _ in 0..20 {
        if pat_studio.form.as_ref().unwrap().val(1) == "+ nuevo rol…" {
            break;
        }
        pat_studio.handle_key(key(KeyCode::Right));
    }
    assert_eq!(pat_studio.form.as_ref().unwrap().val(1), "+ nuevo rol…");
    let triggered = matches!(
        pat_studio.handle_key(key(KeyCode::Enter)),
        StudioEffect::RequestNewRole
    );
    assert!(triggered, "expected + nuevo rol… to emit RequestNewRole");

    let mut creator =
        RolesSkillsStudio::open_new_role_modal(&cfg_root, &project, &cfg, live.clone()).unwrap();
    type_text(&mut creator, "security-auditor");
    let ret = creator.handle_key(key(KeyCode::Enter));
    assert_eq!(
        ret,
        RolesSkillsEffect::RoleCreatedReturn {
            role_name: "security-auditor".into()
        }
    );
    // Feed back into PatternsStudio: form now has `security-auditor` selected!
    pat_studio.apply_created_role("security-auditor".into(), &creator.config);
    assert_eq!(pat_studio.form.as_ref().unwrap().val(1), "security-auditor");

    // 5. Skills tab: create skill from template with validated front matter, edit in $EDITOR,
    //    precedence explanation, toggle global & disabled, assign to roles, and restore built-in.
    studio.handle_key(key(KeyCode::Char('2')));
    assert_eq!(studio.tab, StudioTab::Skills);
    let sk_out = render_text(&studio, 140, 40, false);
    assert!(sk_out.contains("Winning tier:"), "{sk_out}");

    // Create new skill from template
    studio.handle_key(key(KeyCode::Char('n')));
    type_text(&mut studio, "my-lint-skill");
    let eff = studio.handle_key(key(KeyCode::Enter));
    assert_eq!(eff, RolesSkillsEffect::ConfigChanged);
    assert!(studio.notice.contains("next_start"), "{}", studio.notice);

    // Edit in $EDITOR: invalid front matter rejected; valid front matter saved!
    let ed_eff = studio.handle_key(key(KeyCode::Char('e')));
    assert!(matches!(ed_eff, RolesSkillsEffect::OpenEditor { .. }));
    let bad = studio.apply_editor_result("no front matter here".into());
    assert_eq!(bad, RolesSkillsEffect::Stay);
    assert!(
        studio.notice.contains("Invalid SKILL.md"),
        "{}",
        studio.notice
    );

    let ed_eff2 = studio.handle_key(key(KeyCode::Char('e')));
    assert!(matches!(ed_eff2, RolesSkillsEffect::OpenEditor { .. }));
    let good = studio.apply_editor_result(
        "---\nname: my-lint-skill\ndescription: Run custom lint checks.\n---\n\n# my-lint-skill\n\n- Check clippy.\n"
            .into(),
    );
    assert_eq!(good, RolesSkillsEffect::ConfigChanged);

    // Toggle global (`g`) & assign to roles (`a`)
    let eff_g = studio.handle_key(key(KeyCode::Char('g')));
    assert_eq!(eff_g, RolesSkillsEffect::ConfigChanged);
    assert!(studio.notice.contains("next_start"), "{}", studio.notice);

    studio.handle_key(key(KeyCode::Char('a')));
    studio.handle_key(key(KeyCode::Char(' '))); // toggle first role
    let eff_a = studio.handle_key(key(KeyCode::Enter));
    assert_eq!(eff_a, RolesSkillsEffect::ConfigChanged);

    // Override a built-in skill (`debug`) and restore it (`r`).
    let debug_idx = studio
        .skills
        .iter()
        .position(|d| d.name == "debug")
        .unwrap();
    studio.selected_skill = debug_idx;
    let _ = studio.handle_key(key(KeyCode::Char('e')));
    let _ = studio.apply_editor_result(
        "---\nname: debug\ndescription: Custom debug.\n---\n\n# debug\n\n- Custom rule.\n".into(),
    );
    let restored = studio.handle_key(key(KeyCode::Char('r')));
    assert_eq!(restored, RolesSkillsEffect::ConfigChanged);
    assert!(
        studio.notice.contains("restored built-in"),
        "{}",
        studio.notice
    );

    // 6. Spawn tab: role skills pre-checked, toggle one skill per-agent, spawn returns exact overrides!
    studio.handle_key(key(KeyCode::Char('3')));
    assert_eq!(studio.tab, StudioTab::Spawn);
    let spawn_out = render_text(&studio, 80, 24, true);
    assert!(spawn_out.is_ascii(), "Spawn 80x24 ASCII leak:\n{spawn_out}");
    assert!(spawn_out.contains("Skills for this agent"), "{spawn_out}");
    // Tab into skills checklist, toggle first skill, Tab into task, type goal, Enter -> SpawnAgent!
    studio.handle_key(key(KeyCode::Tab));
    let toggled_name = studio.spawn_skills[0].0.clone();
    let expected_override = !studio.spawn_skills[0].2;
    studio.handle_key(key(KeyCode::Char(' ')));
    studio.handle_key(key(KeyCode::Tab));
    type_text(&mut studio, "Fix regression");
    let spawned = studio.handle_key(key(KeyCode::Enter));
    match spawned {
        RolesSkillsEffect::SpawnAgent {
            skill_overrides,
            task,
            ..
        } => {
            assert_eq!(skill_overrides.get(&toggled_name), Some(&expected_override));
            assert_eq!(task, "Fix regression");
        }
        other => panic!("expected SpawnAgent, got {other:?}"),
    }

    let _ = fs::remove_dir_all(&root);
}
