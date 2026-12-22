use poimen_config::{Current, Source, config_root, load, resolve, user_file};
use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

fn fixture(name: &str) -> String {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/config/scopes")
        .join(name);
    fs::read_to_string(p).unwrap()
}

/// A scratch directory that removes itself.
struct Tmp(PathBuf);

impl Tmp {
    fn new() -> Tmp {
        static N: AtomicU32 = AtomicU32::new(0);
        let p = std::env::temp_dir().join(format!(
            "poimen-config-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        fs::create_dir(&p).unwrap();
        Tmp(p)
    }

    fn euid(&self) -> u32 {
        fs::metadata(&self.0).unwrap().uid()
    }

    /// Lay out `<root>/poimen/config.toml` with explicit modes, so results do not depend on the umask.
    fn user(&self, text: &str) -> PathBuf {
        let dir = self.0.join("poimen");
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let f = dir.join("config.toml");
        fs::write(&f, text).unwrap();
        fs::set_permissions(&f, fs::Permissions::from_mode(0o600)).unwrap();
        f
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn chmod(p: &Path, mode: u32) {
    fs::set_permissions(p, fs::Permissions::from_mode(mode)).unwrap();
}

// ---- resolution ----

#[test]
fn with_no_files_everything_comes_from_defaults() {
    let r = resolve(None, None).unwrap();
    assert_eq!(r.config, Default::default());
    assert!(r.sources.values().all(|s| *s == Source::Default));
}

#[test]
fn the_user_file_wins_over_defaults_and_is_recorded() {
    let r = resolve(Some((&fixture("user.toml"), "user.toml")), None).unwrap();
    assert_eq!(r.config.session.max_concurrent, 8);
    assert_eq!(
        r.config.session.default_shell_profile.as_deref(),
        Some("bash")
    );
    assert_eq!(
        r.sources["session.max_concurrent"],
        Source::User("user.toml".into())
    );
    assert_eq!(r.sources["terminal.max_paste_bytes"], Source::Default);
}

#[test]
fn a_project_file_can_tighten_limits_and_select_a_provider() {
    let r = resolve(
        Some((&fixture("user.toml"), "user.toml")),
        Some((&fixture("project-tighten.toml"), "project.toml")),
    )
    .unwrap();
    assert_eq!(
        (
            r.config.session.max_concurrent,
            r.config.terminal.scrollback_lines
        ),
        (4, 5000)
    );
    assert_eq!(r.config.agents.default_provider.as_deref(), Some("codex"));
    assert_eq!(
        r.sources["session.max_concurrent"],
        Source::Project("project.toml".into())
    );
    assert_eq!(
        r.sources["shell_profiles"],
        Source::User("user.toml".into())
    );
    assert_eq!(
        r.config.shell_profiles.len(),
        2,
        "profiles still come from the user file"
    );
}

#[test]
fn a_project_file_cannot_exceed_a_user_limit() {
    let e = resolve(
        Some((&fixture("user.toml"), "user.toml")),
        Some((&fixture("project-exceed.toml"), "project.toml")),
    )
    .unwrap_err();
    assert_eq!(e.key.as_deref(), Some("session.max_concurrent"));
    assert!(
        e.message.contains("exceeds the limit 8 set by user.toml"),
        "{e}"
    );
    assert_eq!(e.file, "project.toml");
}

#[test]
fn a_project_file_cannot_exceed_the_built_in_default_either() {
    let e = resolve(
        None,
        Some((&fixture("project-exceed.toml"), "project.toml")),
    )
    .unwrap_err();
    assert!(
        e.message
            .contains("exceeds the limit 32 set by the built-in default"),
        "{e}"
    );
}

#[test]
fn a_project_file_cannot_define_an_executable() {
    let e = resolve(
        Some((&fixture("user.toml"), "user.toml")),
        Some((&fixture("project-profile.toml"), "project.toml")),
    )
    .unwrap_err();
    assert_eq!(e.key.as_deref(), Some("shell_profiles"));
    assert!(e.message.contains("user scope only"), "{e}");
}

#[test]
fn a_project_cannot_select_a_profile_the_user_never_approved() {
    let e = resolve(
        Some((&fixture("user.toml"), "user.toml")),
        Some((&fixture("project-unknown-profile.toml"), "project.toml")),
    )
    .unwrap_err();
    assert_eq!(e.key.as_deref(), Some("session.default_shell_profile"));
    assert_eq!(
        e.file, "project.toml",
        "the project file is blamed for the selection"
    );
}

// ---- finding the files ----

#[test]
fn the_config_root_follows_xdg_then_home() {
    let o = |s: &str| Some(OsStr::new(s).to_owned());
    let (x, h) = (o("/xdg"), o("/home/u"));
    assert_eq!(
        config_root(x.as_deref(), h.as_deref()).unwrap(),
        PathBuf::from("/xdg")
    );
    assert_eq!(
        config_root(None, h.as_deref()).unwrap(),
        PathBuf::from("/home/u/.config")
    );
    let rel = o("relative/dir");
    assert_eq!(
        config_root(rel.as_deref(), h.as_deref()).unwrap(),
        PathBuf::from("/home/u/.config"),
        "a relative XDG path is ignored"
    );
    assert!(config_root(None, None).is_err());
    assert_eq!(
        user_file(Path::new("/xdg")),
        PathBuf::from("/xdg/poimen/config.toml")
    );
}

#[test]
fn absent_files_are_not_an_error() {
    let t = Tmp::new();
    assert_eq!(
        load(&t.0, None, t.euid()).unwrap().config,
        Default::default()
    );
    assert!(
        load(
            &t.0.join("missing"),
            Some(&t.0.join("no-project.toml")),
            t.euid()
        )
        .is_ok()
    );
}

#[test]
fn a_valid_user_file_on_disk_is_loaded() {
    let t = Tmp::new();
    t.user(&fixture("user.toml"));
    let r = load(&t.0, None, t.euid()).unwrap();
    assert_eq!(r.config.session.max_concurrent, 8);
    assert!(
        matches!(&r.sources["session.max_concurrent"], Source::User(f) if f.ends_with("poimen/config.toml"))
    );
}

// ---- permissions (poimen#69) ----

#[test]
fn a_user_owned_root_is_accepted_whatever_its_mode() {
    let t = Tmp::new();
    t.user(&fixture("user.toml"));
    for mode in [0o700, 0o755, 0o775] {
        chmod(&t.0, mode);
        assert!(
            load(&t.0, None, t.euid()).is_ok(),
            "root mode {mode:o} should be accepted"
        );
    }
    // A root made with the default umask (775 under umask 0002) must work too.
    let made_by_umask = Tmp::new();
    let root = made_by_umask.0.join("cfg");
    fs::create_dir(&root).unwrap();
    assert!(load(&root, None, made_by_umask.euid()).is_ok());
}

#[test]
fn a_root_that_is_a_symlink_is_followed() {
    let t = Tmp::new();
    let real = t.0.join("real");
    fs::create_dir(&real).unwrap();
    let link = t.0.join("link");
    symlink(&real, &link).unwrap();
    assert!(load(&link, None, t.euid()).is_ok());
}

#[test]
fn a_root_owned_by_someone_else_is_rejected() {
    let t = Tmp::new();
    let e = load(&t.0, None, t.euid() + 1).unwrap_err();
    assert!(e.message.contains("owned by the current user"), "{e}");
}

#[test]
fn the_poimen_directory_and_file_must_be_closed_to_group_and_others() {
    for (target, mode) in [
        ("dir", 0o775),
        ("dir", 0o707),
        ("file", 0o664),
        ("file", 0o606),
    ] {
        let t = Tmp::new();
        let f = t.user(&fixture("user.toml"));
        let path = if target == "dir" {
            f.parent().unwrap().to_owned()
        } else {
            f.clone()
        };
        chmod(&path, mode);
        let e = load(&t.0, None, t.euid()).unwrap_err();
        assert!(
            e.message.contains("writable by group or others") && e.message.contains("chmod go-w"),
            "{target} {mode:o}: {e}"
        );
        assert_eq!(e.file, path.display().to_string());
        chmod(&path, if target == "dir" { 0o700 } else { 0o600 });
        assert!(load(&t.0, None, t.euid()).is_ok(), "fixed by chmod");
    }
}

#[test]
fn links_and_foreign_owners_below_the_root_are_rejected() {
    let t = Tmp::new();
    let f = t.user(&fixture("user.toml"));
    assert!(load(&t.0, None, t.euid() + 1).is_err());
    // file replaced by a symlink to a valid file elsewhere
    let elsewhere = t.0.join("elsewhere.toml");
    fs::write(&elsewhere, fixture("user.toml")).unwrap();
    fs::remove_file(&f).unwrap();
    symlink(&elsewhere, &f).unwrap();
    assert!(
        load(&t.0, None, t.euid())
            .unwrap_err()
            .message
            .contains("not a link")
    );
    // directory replaced by a symlink
    let t2 = Tmp::new();
    let real = t2.0.join("real");
    fs::DirBuilder::new().mode(0o700).create(&real).unwrap();
    fs::write(real.join("config.toml"), fixture("user.toml")).unwrap();
    symlink(&real, t2.0.join("poimen")).unwrap();
    assert!(
        load(&t2.0, None, t2.euid())
            .unwrap_err()
            .message
            .contains("not a link")
    );
}

#[test]
fn oversized_and_symlinked_project_files_are_rejected() {
    let t = Tmp::new();
    let big = t.0.join("big.toml");
    fs::write(
        &big,
        format!("schema_version = 1\n# {}\n", "x".repeat(70_000)),
    )
    .unwrap();
    assert!(
        load(&t.0, Some(&big), t.euid())
            .unwrap_err()
            .message
            .contains("byte limit")
    );
    let link = t.0.join("link.toml");
    symlink(t.0.join("big.toml"), &link).unwrap();
    assert!(
        load(&t.0, Some(&link), t.euid())
            .unwrap_err()
            .message
            .contains("not a link")
    );
}

// ---- reload ----

#[test]
fn a_failed_reload_keeps_the_last_valid_configuration() {
    let t = Tmp::new();
    let f = t.user(&fixture("user.toml"));
    let mut cur = Current::load(&t.0, None, t.euid()).unwrap();
    assert_eq!(cur.get().config.session.max_concurrent, 8);

    fs::write(&f, fixture("user-invalid.toml")).unwrap();
    let e = cur.reload(&t.0, None, t.euid()).unwrap_err();
    assert!(e.message.contains("colour"), "{e}");
    assert_eq!(
        cur.get().config.session.max_concurrent,
        8,
        "still the last valid value"
    );

    fs::write(&f, "schema_version = 1\n[session]\nmax_concurrent = 2\n").unwrap();
    cur.reload(&t.0, None, t.euid()).unwrap();
    assert_eq!(cur.get().config.session.max_concurrent, 2);
}

#[test]
fn project_files_cannot_override_user_tui_theme_or_keymap() {
    for (section, body) in [
        ("tui", "schema_version = 1\n[tui]\nsidebar_open = false\n"),
        ("theme", "schema_version = 1\n[theme]\npreset = \"light\"\n"),
        (
            "keymap",
            "schema_version = 1\n[keymap]\nprefix = \"ctrl-a\"\n",
        ),
    ] {
        let e = resolve(None, Some((body, "project.toml"))).unwrap_err();
        assert_eq!(e.key.as_deref(), Some(section), "{e}");
        assert!(e.message.contains("user scope only"), "{e}");
    }
}

#[test]
fn write_default_user_config_creates_private_loadable_file() {
    let t = Tmp::new();
    let path = poimen_config::write_default_user_config(&t.0, false).unwrap();
    assert!(path.exists());
    // Must refuse overwrite without --force.
    assert!(poimen_config::write_default_user_config(&t.0, false).is_err());
    // Must pass strict permission and schema checks under any umask.
    let resolved = load(&t.0, None, t.euid()).unwrap();
    assert_eq!(resolved.config, poimen_config::Config::default());
    assert!(poimen_config::write_default_user_config(&t.0, true).is_ok());
}

#[test]
fn projects_cannot_elevate_a_role_or_enable_delegation() {
    for assignment in [
        "reviewer.can_spawn=true",
        "custom.can_spawn=true",
        "reviewer.permission_ceiling='full'",
        "reviewer.read_only_default=false",
        "coder.resource_role='lead'",
    ] {
        let project = format!("schema_version=1\n[roles]\n{assignment}\n");
        assert!(
            resolve(None, Some((&project, "project"))).is_err(),
            "{assignment}"
        );
    }
    let restricted = "schema_version=1\n[roles.brain]\ncan_spawn=false\npermission_ceiling='ask'\n";
    assert!(
        !resolve(None, Some((restricted, "project")))
            .unwrap()
            .config
            .roles["brain"]
            .can_spawn
    );
}

#[test]
fn config_initialization_and_reload_leave_links_untouched() {
    let t = Tmp::new();
    let dir = t.0.join("poimen");
    fs::create_dir(&dir).unwrap();
    let target = t.0.join("preserve");
    fs::write(&target, b"original").unwrap();
    for name in ["config.toml", "init.lua"] {
        let path = dir.join(name);
        symlink(&target, &path).unwrap();
        let result = if name == "init.lua" {
            poimen_config::write_default_user_lua(&t.0, true)
        } else {
            poimen_config::write_default_user_config(&t.0, true)
        };
        assert!(result.is_err());
        assert!(load(&t.0, None, t.euid()).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"original");
        fs::remove_file(path).unwrap();
    }
    let alias = t.0.join(".poimen");
    symlink(&dir, &alias).unwrap();
    assert!(load(&t.0, Some(&alias.join("config.toml")), t.euid()).is_err());
}

#[test]
fn required_capabilities_survive_export_and_cannot_be_removed_by_project() {
    let user = "schema_version = 1\n[roles.coder]\nrequired_capabilities = ['instructions']\n";
    let project = "schema_version = 1\n[roles.coder]\nrequired_capabilities = []\n";
    let role = &resolve(Some((user, "user")), None).unwrap().config.roles["coder"];
    let exported = poimen_config::export_role_toml(role).unwrap();
    let imported = poimen_config::parse_imported_roles_toml(&exported, "role").unwrap();
    assert_eq!(
        imported[0].required_capabilities,
        role.required_capabilities
    );
    let error = resolve(Some((user, "user")), Some((project, "project"))).unwrap_err();
    assert_eq!(
        error.key.as_deref(),
        Some("roles.coder.required_capabilities")
    );
    assert!(resolve(Some((&user.replace("instructions", "typo"), "user")), None).is_err());
}

#[test]
fn projects_can_extend_but_not_replace_the_users_team() {
    let user = r#"schema_version = 1
[roles.inspector]
worktree = true
[patterns.team]
steps = [{role="inspector"}]
"#;
    let lua = r#"return {roles={inspector={prompt="user instructions",must_differ_from="coder"}}}"#;
    let apply = |body: &str| {
        let project = format!("schema_version=1\n{body}");
        poimen_config::resolve_with_lua(
            Some((user, "user")),
            Some((lua, "init.lua")),
            Some((&project, "project")),
        )
    };
    for (section, changes, key) in [
        ("roles.coder", "worktree=false", "roles.coder.worktree"),
        (
            "roles.inspector",
            "worktree=false",
            "roles.inspector.worktree",
        ),
        (
            "roles.inspector",
            "prompt='replacement'",
            "roles.inspector.prompt",
        ),
        (
            "roles.inspector",
            "must_differ_from='tester'",
            "roles.inspector.must_differ_from",
        ),
        ("patterns.team", "steps=[{role='tester'}]", "patterns.team"),
        (
            "patterns.bugfix-fast",
            "steps=[{role='tester'}]",
            "patterns.bugfix-fast",
        ),
    ] {
        let e = apply(&format!("[{section}]\n{changes}")).unwrap_err();
        assert_eq!(e.file, "project");
        assert_eq!(e.key.as_deref(), Some(key));
    }
    let valid = apply(
        r#"
[roles.inspector]
skills=["debug"]
worktree=true
permission_ceiling="ask"
[roles.local]
prompt="project instructions"
vendor="simulator"
[patterns.local]
steps=[{role="local"}]
"#,
    )
    .unwrap();
    let role = &valid.config.roles["inspector"];
    assert_eq!(role.prompt.as_deref(), Some("user instructions"));
    assert_eq!(role.skills, ["debug"]);
    assert_eq!(role.must_differ_from.as_deref(), Some("coder"));
    assert_eq!(valid.config.patterns["local"].steps[0].role, "local");
}
