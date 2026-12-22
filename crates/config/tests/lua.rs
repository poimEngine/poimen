use poimen_config::{
    BorderStyle, Config, Current, RgbColor, Source, ThemePreset, load, resolve_with_lua,
    user_lua_file, write_default_user_config, write_default_user_lua,
};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

struct Tmp(PathBuf);

impl Tmp {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let p = std::env::temp_dir().join(format!(
            "poimen-lua-cfg-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        fs::create_dir(&p).unwrap();
        Self(p)
    }

    fn euid(&self) -> u32 {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(&self.0).unwrap().uid()
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn lua_setup_and_returned_table_overlay_toml_and_record_source() {
    let toml = r#"
schema_version = 1
[terminal]
scrollback_lines = 5000
[theme]
preset = "dark"
[keymap]
prefix = "ctrl-b"
"#;
    let lua = r##"
local accent = "#00ffaa"
poimen.setup({
  theme = {
    preset = "light",
    accent_pty = accent,
  },
  keymap = {
    prefix = "ctrl-a",
    reload_config = "r",
    split_vertical = "%",
    split_horizontal = "\"",
  },
})
return {
  tui = {
    border_style = "ascii",
    sidebar_width = 26,
  },
}
"##;
    let resolved =
        resolve_with_lua(Some((toml, "config.toml")), Some((lua, "init.lua")), None).unwrap();

    assert_eq!(resolved.config.terminal.scrollback_lines, 5000);
    assert_eq!(
        resolved.sources["terminal.scrollback_lines"],
        Source::User("config.toml".into())
    );
    assert_eq!(resolved.config.theme.preset, ThemePreset::Light);
    assert_eq!(
        resolved.config.theme.accent_pty,
        Some(RgbColor {
            r: 0x00,
            g: 0xff,
            b: 0xaa
        })
    );
    assert_eq!(resolved.sources["theme"], Source::User("init.lua".into()));
    assert_eq!(resolved.config.keymap.prefix, "ctrl-a");
    assert_eq!(resolved.config.keymap.split_vertical, "%");
    assert_eq!(resolved.config.keymap.split_horizontal, "\"");
    assert_eq!(resolved.config.tui.border_style, BorderStyle::Ascii);
    assert_eq!(resolved.config.tui.sidebar_width, Some(26));
}

#[test]
fn lua_validation_and_runtime_errors_fail_cleanly_and_keep_previous_config_on_reload() {
    // Starter Lua template must parse cleanly and match defaults.
    let t = Tmp::new();
    write_default_user_config(&t.0, false).unwrap();
    let lua_path = write_default_user_lua(&t.0, false).unwrap();
    assert_eq!(lua_path, user_lua_file(&t.0));
    let mut cur = Current::load(&t.0, None, t.euid()).unwrap();
    assert_eq!(cur.get().config, Config::default());

    // Valid Lua update applies on live reload.
    fs::write(
        &lua_path,
        r#"poimen.setup({ keymap = { prefix = "ctrl-a" }, theme = { preset = "ansi" } })"#,
    )
    .unwrap();
    cur.reload(&t.0, None, t.euid()).unwrap();
    assert_eq!(cur.get().config.keymap.prefix, "ctrl-a");
    assert_eq!(cur.get().config.theme.preset, ThemePreset::Ansi);

    // Invalid hex color in Lua fails and keeps previous valid config intact.
    fs::write(
        &lua_path,
        r#"poimen.setup({ theme = { accent_pty = "not-a-color" } })"#,
    )
    .unwrap();
    let err = cur.reload(&t.0, None, t.euid()).unwrap_err();
    assert_eq!(err.key.as_deref(), Some("theme.accent_pty"));
    assert_eq!(cur.get().config.keymap.prefix, "ctrl-a");

    // Lua syntax error fails and keeps previous valid config intact.
    fs::write(&lua_path, "poimen.setup({ broken = ").unwrap();
    let err = cur.reload(&t.0, None, t.euid()).unwrap_err();
    assert!(err.message.contains("lua error"), "{err}");
    assert_eq!(cur.get().config.keymap.prefix, "ctrl-a");

    // Unknown field in Lua table is rejected.
    fs::write(&lua_path, r#"poimen.setup({ bogus_section = {} })"#).unwrap();
    assert!(cur.reload(&t.0, None, t.euid()).is_err());

    // Forbidden ctrl-c prefix in Lua is rejected.
    fs::write(
        &lua_path,
        r#"poimen.setup({ keymap = { prefix = "ctrl-c" } })"#,
    )
    .unwrap();
    let err = cur.reload(&t.0, None, t.euid()).unwrap_err();
    assert_eq!(err.key.as_deref(), Some("keymap.prefix"));
}

#[test]
fn lua_file_enforces_private_permissions_and_rejects_symlinks() {
    let t = Tmp::new();
    let lua_path = write_default_user_lua(&t.0, false).unwrap();

    // Group-writable init.lua is refused.
    fs::set_permissions(&lua_path, fs::Permissions::from_mode(0o664)).unwrap();
    let err = load(&t.0, None, t.euid()).unwrap_err();
    assert!(err.message.contains("writable by group or others"), "{err}");

    // Symlinked init.lua is refused.
    let external = t.0.join("elsewhere.lua");
    fs::write(&external, "poimen.setup({})").unwrap();
    fs::remove_file(&lua_path).unwrap();
    symlink(&external, &lua_path).unwrap();
    let err = load(&t.0, None, t.euid()).unwrap_err();
    assert!(err.message.contains("not a link"), "{err}");
}

#[test]
fn init_exposes_configuration_helpers_without_process_or_file_apis() {
    for (script, missing) in [
        ("return os.execute('')", "os"),
        ("return io.popen('')", "io"),
        ("return require('os')", "require"),
        ("return loadfile('')", "loadfile"),
    ] {
        let err = resolve_with_lua(None, Some((script, "init.lua")), None).unwrap_err();
        assert!(err.message.contains(missing), "{err}");
    }
    let script = r#"
        assert(_G == nil and debug == nil and load == nil and package == nil)
        assert(coroutine == nil and pcall == nil and xpcall == nil)
        poimen.setup({tui = {sidebar_width = math.max(24, 26)}})
        return {theme = {preset = string.lower("LIGHT")}}
    "#;
    let valid = resolve_with_lua(None, Some((script, "init.lua")), None).unwrap();
    assert_eq!(valid.config.tui.sidebar_width, Some(26));
    assert_eq!(valid.config.theme.preset, ThemePreset::Light);
}

#[test]
fn lua_limits_keep_the_previous_configuration_and_reset_on_reload() {
    let t = Tmp::new();
    let path = write_default_user_lua(&t.0, false).unwrap();
    let mut current = Current::load(&t.0, None, t.euid()).unwrap();
    for (script, reason) in [
        ("while true do end", "instruction limit"),
        ("return string.rep('x', 9 * 1024 * 1024)", "memory"),
        ("for i = 1, 65 do poimen.setup({}) end", "too many"),
    ] {
        fs::write(&path, script).unwrap();
        let err = current.reload(&t.0, None, t.euid()).unwrap_err();
        assert!(err.message.contains(reason), "{err}");
        assert_eq!(current.get().config, Config::default());
    }
    fs::write(&path, "return {theme = {preset = 'light'}}").unwrap();
    current.reload(&t.0, None, t.euid()).unwrap();
    assert_eq!(current.get().config.theme.preset, ThemePreset::Light);
}

#[test]
fn lua_overrides_only_matching_shell_profiles() {
    let toml = r#"
schema_version = 1
[session]
default_shell_profile = "plain"
[shell_profiles.plain]
program = "/bin/sh"
[shell_profiles.login]
program = "/bin/bash"
args = ["-l"]
"#;
    let lua = r#"
poimen.setup({shell_profiles = {extra = {program = "/bin/fish"}}})
return {shell_profiles = {login = {program = "/bin/zsh"}}}
"#;
    let resolve = |project| {
        resolve_with_lua(
            Some((toml, "config.toml")),
            Some((lua, "init.lua")),
            project,
        )
    };
    let resolved = resolve(None).unwrap();
    let profiles = &resolved.config.shell_profiles;
    assert_eq!(
        resolved.config.session.default_shell_profile.as_deref(),
        Some("plain")
    );
    assert_eq!(profiles.len(), 3);
    assert_eq!(profiles["plain"].program, "/bin/sh");
    assert_eq!(profiles["extra"].program, "/bin/fish");
    assert_eq!(profiles["login"].program, "/bin/zsh");
    assert!(profiles["login"].args.is_empty());
    assert_eq!(
        resolved.sources["shell_profiles"],
        Source::User("init.lua".into())
    );

    let project = "schema_version = 1\n[session]\ndefault_shell_profile = 'extra'";
    let selected = resolve(Some((project, "project.toml"))).unwrap();
    assert_eq!(
        selected.config.session.default_shell_profile.as_deref(),
        Some("extra")
    );
    let project = "schema_version = 1\n[shell_profiles.plain]\nprogram = '/bin/bash'";
    let err = resolve(Some((project, "project.toml"))).unwrap_err();
    assert_eq!(err.key.as_deref(), Some("shell_profiles"));
}
