//! Plugin manifests and the user's `[plugins.<id>]` preference (#175).

use poimen_config::plugins::{Permission, check, discover};
use poimen_config::{ConfigError, load, resolve, resolve_with_lua};
use std::fs::{self, Permissions};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};

const MANIFEST: &str = include_str!("../../../tests/fixtures/plugins/aviso/plugin.toml");
const CODE: &str = include_str!("../../../tests/fixtures/plugins/aviso/main.lua");

struct Root(PathBuf);

impl Root {
    fn new(label: &str) -> Self {
        let p = std::env::temp_dir().join(format!("poimen-plugins-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        let root = Self(p);
        root.dir("poimen/plugins");
        root
    }

    fn dir(&self, rel: &str) -> PathBuf {
        let mut p = self.0.clone();
        fs::create_dir_all(&p).unwrap();
        for part in Path::new(rel) {
            p.push(part);
            if !p.exists() {
                fs::create_dir(&p).unwrap();
            }
            fs::set_permissions(&p, Permissions::from_mode(0o700)).unwrap();
        }
        p
    }

    fn file(&self, rel: &str, content: impl AsRef<[u8]>) -> PathBuf {
        let p = self.0.join("poimen").join(rel);
        fs::write(&p, content).unwrap();
        fs::set_permissions(&p, Permissions::from_mode(0o600)).unwrap();
        p
    }

    fn plugin(&self, dir: &str, manifest: &str) {
        self.dir(&format!("poimen/plugins/{dir}"));
        self.file(&format!("plugins/{dir}/plugin.toml"), manifest);
        self.file(&format!("plugins/{dir}/main.lua"), CODE);
    }

    fn uid(&self) -> u32 {
        fs::metadata(&self.0).unwrap().uid()
    }

    fn refused(&self, id: &str) -> ConfigError {
        check(&self.0, id, self.uid()).expect_err(id)
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn the_documented_example_is_valid_and_keeps_the_checked_bytes() {
    let root = Root::new("example");
    root.plugin("aviso", MANIFEST);
    let p = check(&root.0, "aviso", root.uid()).unwrap();
    assert_eq!((p.id.as_str(), p.version.as_str()), ("aviso", "1.0.0"));
    assert_eq!(
        p.permissions.into_iter().collect::<Vec<_>>(),
        [Permission::SessionsRead, Permission::UiNotify]
    );
    assert_eq!((p.manifest.as_str(), p.code.as_str()), (MANIFEST, CODE));
}

#[test]
fn checking_never_runs_the_code() {
    let root = Root::new("no-run");
    root.plugin("aviso", MANIFEST);
    // Would never return, or would fail, if it were evaluated.
    root.file("plugins/aviso/main.lua", "error('ran') while true do end");
    assert!(check(&root.0, "aviso", root.uid()).is_ok());
}

#[test]
fn bad_manifests_name_the_file_the_key_and_the_cause() {
    let root = Root::new("bad");
    for (from, to, key, cause) in [
        ("api = 1", "api = 2", "api", "supports 1"),
        ("api = 1", "api = 2\nfuture = true", "api", "supports 1"),
        ("api = 1", "api = \"1\"", "api", "supports 1"),
        ("api = 1\n", "", "api", "missing"),
        ("id = \"aviso\"", "id = \"otro\"", "id", "directory"),
        ("id = \"aviso\"\n", "", "id", "missing"),
        ("\"1.0.0\"", "\"1.0\"", "version", "semantic version"),
        ("\"1.0.0\"", "\"01.0.0\"", "version", "semantic version"),
        ("main.lua", "../main.lua", "entry", "main.lua"),
        ("main.lua", "/etc/passwd", "entry", "main.lua"),
        ("ui.notify", "pty.write", "permissions", "pty.write"),
        ("ui.notify", "sessions.read", "permissions", "repeated"),
        (
            "api = 1",
            "api = 1\nautor = \"x\"",
            "autor",
            "unknown field",
        ),
        ("api = 1", "api = 1\napi = 1", "api", "duplicate key"),
    ] {
        root.plugin("aviso", &MANIFEST.replacen(from, to, 1));
        let e = root.refused("aviso");
        let text = e.to_string();
        assert!(e.file.ends_with("plugins/aviso/plugin.toml"), "{text}");
        assert!(text.contains(key) && text.contains(cause), "{to}: {text}");
    }
}

#[test]
fn a_second_directory_cannot_claim_the_same_id() {
    let root = Root::new("duplicate");
    root.plugin("aviso", MANIFEST);
    root.plugin("copia", MANIFEST);
    let found = discover(&root.0, root.uid()).unwrap();
    assert!(found["aviso"].is_ok());
    assert_eq!(
        found["copia"].as_ref().unwrap_err().key.as_deref(),
        Some("id")
    );
}

#[test]
fn ids_cannot_leave_the_plugins_directory() {
    let root = Root::new("escape");
    root.plugin("aviso", MANIFEST);
    for id in ["..", ".", "", "../plugins/aviso", "/etc", "aviso/", "a\0b"] {
        root.refused(id);
    }
}

#[test]
fn links_and_unsafe_files_are_refused() {
    let root = Root::new("links");
    root.plugin("aviso", MANIFEST);
    let plugins = root.0.join("poimen/plugins");
    symlink(plugins.join("aviso"), plugins.join("enlace")).unwrap();
    assert!(root.refused("enlace").to_string().contains("link"));
    assert!(discover(&root.0, root.uid()).unwrap()["enlace"].is_err());

    for name in ["plugin.toml", "main.lua"] {
        root.plugin("aviso", MANIFEST);
        let file = plugins.join("aviso").join(name);
        fs::set_permissions(&file, Permissions::from_mode(0o622)).unwrap();
        assert!(root.refused("aviso").to_string().contains("writable"));
        let outside = root.0.join(name);
        fs::rename(&file, &outside).unwrap();
        assert!(root.refused("aviso").file.ends_with(name), "missing {name}");
        symlink(&outside, &file).unwrap();
        assert!(root.refused("aviso").to_string().contains("link"));
        fs::remove_file(&file).unwrap();
    }

    root.plugin("aviso", MANIFEST);
    fs::set_permissions(plugins.join("aviso"), Permissions::from_mode(0o770)).unwrap();
    assert!(root.refused("aviso").to_string().contains("writable"));
}

#[test]
fn a_linked_plugins_directory_is_refused() {
    let root = Root::new("linked-parent");
    root.plugin("aviso", MANIFEST);
    let plugins = root.0.join("poimen/plugins");
    fs::rename(&plugins, root.0.join("fuera")).unwrap();
    symlink(root.0.join("fuera"), &plugins).unwrap();
    root.refused("aviso");
    assert!(discover(&root.0, root.uid()).is_err());
}

#[test]
fn only_bounded_lua_source_is_accepted() {
    let root = Root::new("code");
    root.plugin("aviso", MANIFEST);
    root.file("plugins/aviso/main.lua", b"\x1bLua");
    assert!(root.refused("aviso").to_string().contains("source"));
    root.file("plugins/aviso/main.lua", vec![b' '; 64 * 1024 + 1]);
    assert!(root.refused("aviso").to_string().contains("limit"));
}

#[test]
fn a_broken_plugin_does_not_hide_the_others_or_break_the_configuration() {
    let root = Root::new("isolated");
    root.plugin("aviso", MANIFEST);
    root.plugin("roto", "not toml");
    root.file("plugins/LEEME.md", "notes");
    root.dir("poimen/plugins/.git");
    let found = discover(&root.0, root.uid()).unwrap();
    assert_eq!(found.keys().collect::<Vec<_>>(), ["aviso", "roto"]);
    assert!(found["aviso"].is_ok() && found["roto"].is_err());
    assert!(load(&root.0, None, root.uid()).is_ok());
}

#[test]
fn no_plugins_directory_means_no_plugins() {
    let root = Root::new("none");
    fs::remove_dir(root.0.join("poimen/plugins")).unwrap();
    assert!(discover(&root.0, root.uid()).unwrap().is_empty());
    assert!(
        discover(&root.0.join("missing"), root.uid())
            .unwrap()
            .is_empty()
    );
}

fn user(body: &str) -> String {
    format!("schema_version = 1\n{body}\n")
}

#[test]
fn the_user_file_may_request_a_plugin_and_absent_means_off() {
    assert!(resolve(None, None).unwrap().config.plugins.is_empty());
    let text = user("[plugins.aviso]\nenabled = true\n[plugins.otro]");
    let c = resolve(Some((&text, "user.toml")), None).unwrap().config;
    assert!(c.plugins["aviso"]);
    assert!(!c.plugins["otro"]);
}

#[test]
fn bad_preferences_are_refused() {
    for (body, key) in [
        ("[plugins.\"../x\"]\nenabled = true", "plugins"),
        ("[plugins.aviso]\nenabled = \"yes\"", "enabled"),
        ("[plugins.aviso]\npermissions = []", "permissions"),
        ("[plugins.aviso]\n[plugins.aviso]", "aviso"),
    ] {
        let e = resolve(Some((&user(body), "user.toml")), None).expect_err(body);
        assert!(e.to_string().contains(key), "{body}: {e}");
    }
}

#[test]
fn projects_and_lua_cannot_request_plugins() {
    let on = user("[plugins.aviso]\nenabled = true");
    for body in [
        "[plugins.aviso]\nenabled = true",
        "[plugins.aviso]\nenabled = false",
    ] {
        let e = resolve(Some((&on, "user.toml")), Some((&user(body), "proj.toml"))).unwrap_err();
        assert_eq!(
            (e.file.as_str(), e.key.as_deref()),
            ("proj.toml", Some("plugins"))
        );
    }
    for lua in [
        "poimen.setup({ plugins = { aviso = { enabled = true } } })",
        "return { plugins = { aviso = { enabled = true } } }",
    ] {
        let e = resolve_with_lua(None, Some((lua, "init.lua")), None).unwrap_err();
        assert!(e.to_string().contains("plugins"), "{e}");
    }
    // An unrelated init.lua keeps the preference of the TOML file.
    let lua = "poimen.setup({ tui = { mouse = false } })";
    let r = resolve_with_lua(Some((&on, "user.toml")), Some((lua, "init.lua")), None).unwrap();
    assert!(r.config.plugins["aviso"]);
}
