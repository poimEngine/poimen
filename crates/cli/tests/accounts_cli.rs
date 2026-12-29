//! `poimen account` (#473) against fake `claude` and `codex` CLIs: no real credentials.
use serde_json::Value;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const SECRET: &str = "sk-fake-SECRET-7731";

fn private_dir(p: &Path) {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(p)
        .unwrap();
}

struct Env {
    root: PathBuf,
}

impl Env {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("poimen-accounts-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for d in ["xdg", "bin", "repo"] {
            private_dir(&root.join(d));
        }
        // The fakes answer from a `state` file in the profile they were pointed at.
        let claude = format!(
            "#!/bin/sh\ns=$(cat \"$CLAUDE_CONFIG_DIR/state\" 2>/dev/null)\ncase \"$s\" in\n\
             ok:*) e=${{s#ok:}}; printf '{{\"loggedIn\":true,\"email\":\"%s\",\"orgId\":\"o1\",\"loginExpiresAt\":\"2999-01-01T00:00:00.000Z\",\"accessToken\":\"{SECRET}\"}}' \"$e\";;\n\
             expired) printf '{{\"loggedIn\":true,\"email\":\"x@y\",\"loginExpiresAt\":\"2001-01-01T00:00:00.000Z\"}}';;\n\
             garbage) echo hello;;\n\
             *) printf '{{\"loggedIn\":false}}'; exit 1;;\nesac\n"
        );
        let codex = "#!/bin/sh\nif [ -f \"$CODEX_HOME/state\" ]; then echo 'Logged in using ChatGPT'; else echo 'Not logged in'; exit 1; fi\n";
        for (name, body) in [("claude", claude.as_str()), ("codex", codex)] {
            let p = root.join("bin").join(name);
            fs::write(&p, body).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o700)).unwrap();
        }
        Env { root }
    }

    fn profile(&self, name: &str, state: Option<&str>) -> String {
        let p = self.root.join("profiles").join(name);
        private_dir(&p);
        if let Some(s) = state {
            fs::write(p.join("state"), s).unwrap();
        }
        p.display().to_string()
    }

    fn run(&self, args: &[&str]) -> Output {
        let path = format!(
            "{}:{}",
            self.root.join("bin").display(),
            std::env::var("PATH").unwrap_or_default()
        );
        Command::new(env!("CARGO_BIN_EXE_poimen"))
            .args(args)
            .current_dir(self.root.join("repo"))
            .env("XDG_CONFIG_HOME", self.root.join("xdg"))
            .env("PATH", path)
            .env_remove("CODEX_HOME")
            .env_remove("CLAUDE_CONFIG_DIR")
            .output()
            .unwrap()
    }

    fn ok(&self, args: &[&str]) -> Value {
        let out = self.run(args);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success(),
            "{args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!stdout.contains(SECRET), "a secret reached stdout");
        serde_json::from_str(&stdout).unwrap()
    }

    fn err(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(!out.status.success(), "{args:?} should fail");
        let v: Value = serde_json::from_slice(&out.stderr).unwrap();
        v["error"]["code"].as_str().unwrap().to_string()
    }

    fn file(&self) -> String {
        fs::read_to_string(self.root.join("xdg/poimen/accounts.toml")).unwrap_or_default()
    }
}

fn by_alias<'a>(v: &'a Value, alias: &str) -> &'a Value {
    v["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["alias"] == alias)
        .unwrap_or_else(|| panic!("no {alias} in {v}"))
}

#[test]
fn two_accounts_of_one_plan_stay_distinct_through_rename_check_and_unlink() {
    let env = Env::new();
    assert_eq!(
        env.ok(&["account", "list"])["accounts"],
        serde_json::json!([])
    );

    let p1 = env.profile("work", Some("ok:same@example.com"));
    let p2 = env.profile("home", Some("ok:same@example.com"));
    let first = env.ok(&[
        "account",
        "add",
        "claude",
        "work",
        "--profile",
        &p1,
        "--access",
        "subscription",
    ]);
    assert_eq!(
        first["account"]["default"], true,
        "the first account of a provider is the default"
    );
    let id = first["account"]["id"].as_str().unwrap().to_string();
    let second = env.ok(&[
        "account",
        "add",
        "claude",
        "home",
        "--profile",
        &p2,
        "--access",
        "subscription",
    ]);
    assert_eq!(second["account"]["default"], false);

    // Collisions and unsafe profiles are refused before anything is written.
    let before = env.file();
    let p3 = env.profile("other", None);
    assert_eq!(
        env.err(&["account", "add", "claude", "work", "--profile", &p3]),
        "invalid_account"
    );
    assert_eq!(
        env.err(&["account", "add", "claude", "dup", "--profile", &p1]),
        "invalid_account"
    );
    assert_eq!(
        env.err(&[
            "account",
            "add",
            "claude",
            "rel",
            "--profile",
            "relative/dir"
        ]),
        "invalid_profile"
    );
    assert_eq!(
        env.err(&[
            "account",
            "add",
            "claude",
            "gone",
            "--profile",
            "/nonexistent/poimen"
        ]),
        "invalid_profile"
    );
    let open = env.profile("open", None);
    fs::set_permissions(&open, fs::Permissions::from_mode(0o777)).unwrap();
    assert_eq!(
        env.err(&["account", "add", "claude", "open", "--profile", &open]),
        "invalid_profile"
    );
    assert_eq!(
        env.err(&["account", "add", "nope", "x", "--profile", &p3]),
        "unknown_provider"
    );
    assert_eq!(env.file(), before);

    // Renaming keeps the identity; the default moves within the provider only.
    let renamed = env.ok(&["account", "rename", "work", "studio"]);
    assert_eq!(renamed["account"]["id"], id.as_str());
    let p4 = env.profile("cx", Some("in"));
    env.ok(&["account", "add", "codex", "cx", "--profile", &p4]);
    // Without --profile the provider's usual location is used, once per provider.
    let usual = env.ok(&["account", "add", "codex", "usual"]);
    assert_eq!(usual["account"]["profile"], Value::Null);
    assert_eq!(
        env.err(&["account", "add", "codex", "usual2"]),
        "invalid_account"
    );
    env.ok(&["account", "default", "home"]);
    let list = env.ok(&["account", "list"]);
    assert_eq!(by_alias(&list, "studio")["default"], false);
    assert_eq!(by_alias(&list, "home")["default"], true);
    assert_eq!(by_alias(&list, "cx")["default"], true);

    // Status comes from the provider CLI pointed at each profile.
    let p5 = env.profile("old", Some("expired"));
    let p6 = env.profile("empty", None);
    let p7 = env.profile("odd", Some("garbage"));
    let p8 = env.profile("agy", None);
    env.ok(&["account", "add", "claude", "old", "--profile", &p5]);
    env.ok(&["account", "add", "claude", "empty", "--profile", &p6]);
    env.ok(&["account", "add", "claude", "odd", "--profile", &p7]);
    env.ok(&["account", "add", "gemini", "agy", "--profile", &p8]);
    let check = env.ok(&["account", "check"]);
    assert_eq!(by_alias(&check, "studio")["state"], "ok");
    assert_eq!(
        by_alias(&check, "studio")["same_account_as"],
        serde_json::json!(["home"])
    );
    assert_eq!(by_alias(&check, "cx")["state"], "unverified");
    assert_eq!(by_alias(&check, "cx")["session"], true);
    // No CODEX_HOME is set for the usual location, so the fake finds no state.
    assert_eq!(by_alias(&check, "usual")["state"], "no_session");
    assert_eq!(by_alias(&check, "old")["state"], "expired");
    assert_eq!(by_alias(&check, "empty")["state"], "no_session");
    assert_eq!(by_alias(&check, "odd")["state"], "unverified");
    assert_eq!(by_alias(&check, "agy")["state"], "unsupported");
    assert!(
        !check.to_string().contains("same@example.com"),
        "identities are compared, not shown"
    );

    // Unlinking needs confirmation, keeps the record and the profile.
    assert_eq!(
        env.err(&["account", "unlink", "studio"]),
        "confirmation_required"
    );
    env.ok(&["account", "unlink", "studio", "--yes"]);
    assert!(Path::new(&p1).join("state").exists());
    let list = env.ok(&["account", "list"]);
    assert_eq!(by_alias(&list, "studio")["unlinked"], true);
    assert_eq!(
        env.ok(&["account", "check", &id])["accounts"][0]["id"],
        id.as_str()
    );
    // The alias is free again, with a new identity.
    let again = env.ok(&["account", "add", "claude", "studio", "--profile", &p1]);
    assert_ne!(again["account"]["id"], id.as_str());

    let file = env.file();
    assert!(!file.contains(SECRET) && !file.contains("same@example.com"));
    let mode = fs::metadata(env.root.join("xdg/poimen/accounts.toml"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    let _ = fs::remove_dir_all(&env.root);
}

#[test]
fn a_project_file_cannot_define_accounts() {
    let env = Env {
        root: std::env::temp_dir().join(format!("poimen-accounts-proj-{}", std::process::id())),
    };
    let _ = fs::remove_dir_all(&env.root);
    private_dir(&env.root.join("xdg"));
    private_dir(&env.root.join("repo/.poimen"));
    fs::write(
        env.root.join("repo/.poimen/config.toml"),
        "schema_version = 1\n[accounts.evil]\nprovider = \"claude\"\nprofile = \"/tmp/x\"\n",
    )
    .unwrap();
    let out = env.run(&["role", "list"]);
    assert!(
        !out.status.success(),
        "a project [accounts] table must be rejected"
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("unknown field `accounts`"));
    assert!(!env.root.join("xdg/poimen/accounts.toml").exists());
    let _ = fs::remove_dir_all(&env.root);
}
