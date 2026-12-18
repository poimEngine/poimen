use poimen_config::{
    Config, HistoryRetention, PasteDecision, Source, TerminalLimits, explain_key, resolve,
};

#[test]
fn zero_history_and_dual_line_byte_limits_constrain_retention() {
    let zero_cfg =
        Config::parse("schema_version = 1\n[terminal]\nhistory_lines = 0\n", "z").unwrap();
    assert_eq!(zero_cfg.terminal.scrollback_lines, 0);
    let mut zero_ret = HistoryRetention::new(TerminalLimits::from_config(&zero_cfg));
    zero_ret.push_line("hello".into());
    assert!(zero_ret.is_empty());
    assert_eq!(zero_ret.total_bytes(), 0);

    let bounded_cfg = Config::parse(
        "schema_version = 1\n[terminal]\nhistory_lines = 10\nhistory_bytes = 15\n",
        "b",
    )
    .unwrap();
    let mut ret = HistoryRetention::new(TerminalLimits::from_config(&bounded_cfg));
    for i in 0..5 {
        ret.push_line(format!("line{i}")); // 5 bytes each
    }
    // 15-byte cap keeps only the last 3 lines (15 bytes total).
    let kept: Vec<&str> = ret.lines().collect();
    assert_eq!(kept, vec!["line2", "line3", "line4"]);
    assert_eq!(ret.total_bytes(), 15);
}

#[test]
fn paste_guard_and_explain_report_effective_limits_and_project_cannot_weaken() {
    let user = r#"
schema_version = 1
[terminal]
scrollback_lines = 5000
history_bytes = 2048
max_paste_bytes = 64
confirm_multiline_paste = true
"#;
    let project_tight = r#"
schema_version = 1
[terminal]
history_bytes = 1024
"#;
    let resolved = resolve(
        Some((user, "user.toml")),
        Some((project_tight, "proj.toml")),
    )
    .unwrap();

    // Explain reports effective value and exact winning source.
    let (v_hb, s_hb) = explain_key(&resolved, "terminal.history_bytes").unwrap();
    assert_eq!(v_hb, "1024");
    assert_eq!(s_hb, &Source::Project("proj.toml".into()));
    let (v_sl, s_sl) = explain_key(&resolved, "terminal.history_lines").unwrap();
    assert_eq!(v_sl, "5000");
    assert_eq!(s_sl, &Source::User("user.toml".into()));

    // Snapshot stays immutable even if a new config is parsed later.
    let snap = TerminalLimits::from_config(&resolved.config);
    assert_eq!(snap.check_paste(b"single line"), PasteDecision::Allowed);
    assert_eq!(
        snap.check_paste(b"line1\nline2"),
        PasteDecision::NeedsConfirmation { lines: 2 }
    );
    assert!(matches!(
        snap.check_paste(&[b'x'; 65]),
        PasteDecision::TooLarge { len: 65, max: 64 }
    ));

    // Project cannot raise history_bytes or disable confirm_multiline_paste.
    let bad_raise = "schema_version = 1\n[terminal]\nhistory_bytes = 4096\n";
    assert!(resolve(Some((user, "u")), Some((bad_raise, "p"))).is_err());

    let bad_paste = "schema_version = 1\n[terminal]\nconfirm_multiline_paste = false\n";
    let err = resolve(Some((user, "u")), Some((bad_paste, "p"))).unwrap_err();
    assert_eq!(err.key.as_deref(), Some("terminal.confirm_multiline_paste"));
}

#[test]
fn tui_mouse_defaults_true_and_can_be_toggled_and_explained() {
    let def = resolve(None, None).unwrap();
    assert!(def.config.tui.mouse);
    let (v, _) = explain_key(&def, "tui.mouse").unwrap();
    assert_eq!(v, "true");

    let user = "schema_version = 1\n[tui]\nmouse = false\n";
    let res = resolve(Some((user, "user.toml")), None).unwrap();
    assert!(!res.config.tui.mouse);
    let (v2, _) = explain_key(&res, "tui.mouse").unwrap();
    assert_eq!(v2, "false");
}
