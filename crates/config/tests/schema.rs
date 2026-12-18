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
