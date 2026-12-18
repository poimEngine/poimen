use poimen_config::{Config, SCHEMA_VERSION};
use std::{fs, path::PathBuf};

fn load(name: &str) -> Result<Config, poimen_config::ConfigError> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/config")
        .join(name);
    Config::parse(&fs::read_to_string(&path).unwrap(), name)
}

#[test]
fn the_minimal_example_gets_defaults() {
    assert_eq!(SCHEMA_VERSION, 1);
    assert_eq!(load("minimal.toml").unwrap(), Config::default());
}

#[test]
fn the_full_example_is_read_exactly() {
    let c = load("full.toml").unwrap();
    assert_eq!(c.session.default_shell_profile.as_deref(), Some("bash"));
    assert_eq!(c.session.max_concurrent, 8);
    assert_eq!(c.agents.default_provider.as_deref(), Some("claude"));
    assert_eq!(
        (c.terminal.scrollback_lines, c.terminal.max_paste_bytes),
        (50_000, 1_048_576)
    );
    assert_eq!(c.shell_profiles["bash"].args, ["-l"]);
    // Spaces inside one argument stay inside it.
    assert_eq!(
        c.shell_profiles["with-spaces"].args,
        ["sh", "-c", "echo hello world"]
    );
}

#[test]
fn bad_documents_are_rejected_with_the_file_and_the_key() {
    // (fixture, key the diagnostic must name, text the message must contain)
    let cases = [
        (
            "bad-missing-version.toml",
            Some("schema_version"),
            "missing",
        ),
        (
            "bad-version-2.toml",
            Some("schema_version"),
            "unsupported value 2",
        ),
        (
            "bad-scrollback-range.toml",
            Some("terminal.scrollback_lines"),
            "out of range",
        ),
        (
            "bad-sessions-zero.toml",
            Some("session.max_concurrent"),
            "out of range",
        ),
        (
            "bad-paste-zero.toml",
            Some("terminal.max_paste_bytes"),
            "out of range",
        ),
        (
            "bad-unknown-default-profile.toml",
            Some("session.default_shell_profile"),
            "unknown profile",
        ),
        (
            "bad-empty-program.toml",
            Some("shell_profiles.x.program"),
            "non-empty",
        ),
        (
            "bad-profile-name.toml",
            Some("shell_profiles.a b"),
            "profile names",
        ),
        (
            "bad-provider.toml",
            Some("agents.default_provider"),
            "provider ids",
        ),
        // Errors from the TOML parser carry their own line and column and name the offending key.
        ("bad-unknown-top-key.toml", None, "colour"),
        ("bad-unknown-table-key.toml", None, "scroll_back"),
        ("bad-wrong-type.toml", None, "scrollback_lines"),
        ("bad-negative.toml", None, "scrollback_lines"),
        ("bad-not-toml.toml", None, "line"),
    ];
    for (file, key, text) in cases {
        let e = load(file).expect_err(file);
        assert_eq!(e.file, file);
        assert_eq!(e.key.as_deref(), key, "{file}: {e}");
        assert!(e.message.contains(text), "{file}: {e}");
        assert!(e.to_string().starts_with(file), "{file}: {e}");
    }
}

#[test]
fn a_failed_parse_returns_an_error_and_never_a_partial_config() {
    // Callers keep their previous Config because parse returns Result and has no side effects.
    assert!(
        Config::parse(
            "schema_version = 1\n[terminal]\nscrollback_lines = 5000000\n",
            "x"
        )
        .is_err()
    );
}

#[test]
fn tui_theme_keymap_sections_and_default_template_are_validated() {
    // Starter template must parse cleanly and match defaults.
    let parsed_template = Config::parse(poimen_config::default_template(), "template.toml")
        .expect("default_template must be valid TOML");
    assert_eq!(parsed_template, Config::default());

    // Custom values parse cleanly.
    let custom = Config::parse(
        r##"
schema_version = 1
[tui]
sidebar_open = false
sidebar_width = 24
border_style = "ascii"
ascii_only = true
show_top_bar = false
show_footer = true

[theme]
preset = "light"
bar_bg = "#112233"
accent_pty = "#00ff88"

[keymap]
prefix = "ctrl-a"
new_session = "c"
detach = "q"
reload_config = "r"
split_vertical = "%"
split_horizontal = "\""
next_pane = "o"
zoom_pane = "z"
"##,
        "custom.toml",
    )
    .unwrap();
    assert!(!custom.tui.sidebar_open);
    assert_eq!(custom.tui.sidebar_width, Some(24));
    assert_eq!(custom.tui.border_style, poimen_config::BorderStyle::Ascii);
    assert_eq!(custom.theme.preset, poimen_config::ThemePreset::Light);
    assert_eq!(
        custom.theme.bar_bg,
        Some(poimen_config::RgbColor {
            r: 0x11,
            g: 0x22,
            b: 0x33
        })
    );
    assert_eq!(custom.keymap.prefix, "ctrl-a");
    assert_eq!(custom.keymap.new_session, "c");
    assert_eq!(custom.keymap.split_vertical, "%");
    assert_eq!(custom.keymap.split_horizontal, "\"");
    assert_eq!(custom.keymap.next_pane, "o");
    assert_eq!(custom.keymap.zoom_pane, "z");

    // ctrl-c prefix is forbidden.
    let err =
        Config::parse("schema_version = 1\n[keymap]\nprefix = \"ctrl-c\"\n", "bad").unwrap_err();
    assert_eq!(err.key.as_deref(), Some("keymap.prefix"));

    // Colliding keybindings fail validation.
    let err = Config::parse(
        "schema_version = 1\n[keymap]\nnew_session = \"d\"\ndetach = \"d\"\n",
        "bad",
    )
    .unwrap_err();
    assert!(err.message.contains("duplicate key binding"), "{err}");

    // Bad hex color fails validation with exact key.
    let err =
        Config::parse("schema_version = 1\n[theme]\nbar_bg = \"not-hex\"\n", "bad").unwrap_err();
    assert_eq!(err.key.as_deref(), Some("theme.bar_bg"));
}
