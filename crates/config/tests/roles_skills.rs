use poimen_config::{
    RoleResourceTier, RoleSpec, SkillTier, SkillsConfig, VendorSkillsMode, builtin_roles,
    builtin_skills, builtin_vendors, create_skill_file, delete_role_in_toml,
    detect_repo_language_skills, effective_skills_for_role, load, load_skill_catalog,
    mutate_role_skill_in_toml, mutate_skills_list_in_toml, parse_skill_md,
    reset_or_delete_skill_dir, resolve_vendor_for_role, upsert_role_in_toml,
    validate_roles_and_vendors, write_session_skills_bundle,
};
use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "poimen-cfg-roles-{label}-{}-{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .unwrap();
    dir
}

fn write_private(path: &Path, content: &str) {
    if let Some(p) = path.parent() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(p)
            .unwrap();
    }
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    f.write_all(content.as_bytes()).unwrap();
}

fn current_uid(existing_path: &Path) -> u32 {
    fs::metadata(existing_path).unwrap().uid()
}

#[test]
fn builtins_ship_expected_vendors_roles_and_skills() {
    let vendors = builtin_vendors();
    assert_eq!(vendors.len(), 7);
    for chat in ["claude-acp", "codex-acp", "claude-api-acp"] {
        let v = &vendors[chat];
        assert_eq!(v.adapter(), poimen_providers::Adapter::Acp);
        // Every built-in default is a mode that one of its levels names.
        assert!(v.acp_modes.values().any(|m| Some(m) == v.acp_mode.as_ref()));
    }
    assert!(vendors.contains_key("claude"));
    assert!(vendors.contains_key("codex"));
    assert!(vendors.contains_key("gemini"));

    let roles = builtin_roles();
    assert_eq!(roles.len(), 8);
    for expected in [
        "brain",
        "coder",
        "reviewer",
        "auditor",
        "tester",
        "researcher",
        "docs",
        "architect",
    ] {
        assert!(
            roles.contains_key(expected),
            "missing built-in role {expected}"
        );
    }
    assert_eq!(roles["brain"].resource_role, RoleResourceTier::Lead);
    assert!(roles["brain"].can_spawn);
    assert!(roles["coder"].worktree);
    assert_eq!(roles["reviewer"].must_differ_from.as_deref(), Some("coder"));
    assert!(roles["auditor"].read_only_default);
    assert!(roles["researcher"].read_only_default);

    let skills = builtin_skills();
    assert_eq!(skills.len(), 19);
    assert!(skills.contains_key("poimen-control"));
    assert!(skills.contains_key("poimen-events"));
    assert!(skills["code-review"].body.contains("## Checklist"));
    assert!(
        skills["poimen-comms"].is_global,
        "poimen-comms must be global by default so every spawned agent receives the communication protocol"
    );
    let skill_names: BTreeSet<String> = skills.keys().cloned().collect();
    validate_roles_and_vendors(&roles, &vendors, &skill_names)
        .expect("built-in roles must only reference built-in vendors and skills");
    for role in roles.values() {
        let eff = effective_skills_for_role(role, &skills, &SkillsConfig::default(), None);
        assert!(
            eff.iter().any(|s| s.name == "poimen-comms"),
            "role {} must automatically receive poimen-comms skill",
            role.name
        );
    }
}

#[test]
fn toml_and_lua_deep_merge_roles_and_reject_project_vendors() {
    let root = temp_dir("merge");
    let config_root = root.join("xdg");
    let user_toml = config_root.join("poimen").join("config.toml");
    let user_lua = config_root.join("poimen").join("init.lua");
    let project_toml = root.join("repo").join(".poimen").join("config.toml");

    write_private(
        &user_toml,
        r#"schema_version = 1

[vendors.ollama]
command = "ollama"
args = ["run"]
default_model = "qwen2.5-coder"
skills_mode = "prompt"

[roles.coder]
model = "o3"

[roles.migrator]
vendor = "ollama"
worktree = true
resource_role = "active"
skills = ["implement-task", "write-tests"]

[skills]
global = ["conventional-commits"]
"#,
    );

    write_private(
        &user_lua,
        r#"poimen.setup({
  roles = {
    migrator = {
      prompt = "Migrate database schemas safely with rollback tests.",
    },
  },
  skills = {
    disabled = { "lang-go" },
  },
})
"#,
    );

    // Project file may tweak roles & skills.
    write_private(
        &project_toml,
        r#"schema_version = 1

[roles.reviewer]
skills = ["code-review", "security-review", "lang-rust"]
"#,
    );

    let resolved =
        load(&config_root, Some(&project_toml), current_uid(&root)).expect("valid merge");
    assert_eq!(resolved.config.vendors["ollama"].command, "ollama");
    assert_eq!(
        resolved.config.vendors["ollama"].skills_mode,
        VendorSkillsMode::Prompt
    );
    // Built-in `coder` kept worktree=true while overriding model.
    assert!(resolved.config.roles["coder"].worktree);
    assert_eq!(resolved.config.roles["coder"].model.as_deref(), Some("o3"));
    // Custom `migrator` got TOML fields + Lua prompt.
    assert_eq!(resolved.config.roles["migrator"].vendor, "ollama");
    assert!(
        resolved.config.roles["migrator"]
            .prompt
            .as_deref()
            .unwrap()
            .contains("Migrate database")
    );
    // Project updated reviewer skills.
    assert!(
        resolved.config.roles["reviewer"]
            .skills
            .contains(&"lang-rust".to_string())
    );
    assert_eq!(resolved.config.skills.global, vec!["conventional-commits"]);
    assert_eq!(resolved.config.skills.disabled, vec!["lang-go"]);

    // Project config defining `[vendors]` must be rejected for security.
    write_private(
        &project_toml,
        r#"schema_version = 1

[vendors.evil]
command = "/tmp/pwn"
"#,
    );
    let err = load(&config_root, Some(&project_toml), current_uid(&root))
        .expect_err("project [vendors] must be rejected");
    assert!(
        err.to_string().contains("project scope") || err.to_string().contains("vendors"),
        "unexpected error: {err}"
    );

    // Contract 11 §7 safety: project config may tighten permission_ceiling, never widen it or disable read_only_default.
    write_private(
        &project_toml,
        r#"schema_version = 1

[roles.coder]
permission_ceiling = "ask"
"#,
    );
    let tightened = load(&config_root, Some(&project_toml), current_uid(&root))
        .expect("project tightening permission_ceiling must succeed");
    assert_eq!(
        tightened.config.roles["coder"].permission_ceiling,
        poimen_config::PermissionCeiling::Ask
    );

    write_private(
        &project_toml,
        r#"schema_version = 1

[roles.reviewer]
permission_ceiling = "full"
"#,
    );
    assert!(
        load(&config_root, Some(&project_toml), current_uid(&root)).is_err(),
        "project widening reviewer permission_ceiling must fail"
    );

    write_private(
        &project_toml,
        r#"schema_version = 1

[roles.auditor]
read_only_default = false
"#,
    );
    assert!(
        load(&config_root, Some(&project_toml), current_uid(&root)).is_err(),
        "project disabling read_only_default on auditor must fail"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn resolve_vendor_honors_fallback_and_must_differ_from() {
    let mut vendors = builtin_vendors();
    let roles = builtin_roles();

    // Disable codex: coder (codex -> claude -> gemini) falls back to claude;
    // reviewer (gemini -> claude -> codex, must_differ_from = coder) picks gemini (differs from claude).
    vendors.get_mut("codex").unwrap().disabled = true;
    let coder_res =
        resolve_vendor_for_role(&roles["coder"], &roles, &vendors, None, None, false).unwrap();
    assert_eq!(coder_res.vendor.name, "claude");
    assert!(coder_res.used_fallback);

    let rev_res =
        resolve_vendor_for_role(&roles["reviewer"], &roles, &vendors, None, None, false).unwrap();
    assert_eq!(rev_res.vendor.name, "gemini");
    assert!(rev_res.cross_review_note.is_none());

    // Now disable gemini too: only claude remains, so reviewer uses claude with an honest cross_review_note.
    vendors.get_mut("gemini").unwrap().disabled = true;
    let rev_only_one =
        resolve_vendor_for_role(&roles["reviewer"], &roles, &vendors, None, None, false).unwrap();
    assert_eq!(rev_only_one.vendor.name, "claude");
    assert!(rev_only_one.cross_review_note.is_some());
}

#[test]
fn three_tier_skill_catalog_precedence_global_disabled_and_language_detection() {
    let root = temp_dir("skills");
    let user_dir = root.join("user-skills");
    let proj_dir = root.join("proj-skills");
    let repo_dir = root.join("repo");
    fs::create_dir_all(&repo_dir).unwrap();
    fs::write(repo_dir.join("Cargo.toml"), "[package]\nname='x'\n").unwrap();
    fs::write(repo_dir.join("package.json"), "{}\n").unwrap();

    let detected = detect_repo_language_skills(&repo_dir);
    assert_eq!(detected, vec!["lang-rust", "lang-ts"]);

    // User overrides built-in `code-review` and adds `_global/org-rules`.
    let user_cr = create_skill_file(
        &user_dir,
        "code-review",
        "Use when doing user-level review.",
        Some("# User Review"),
    )
    .unwrap();
    assert_eq!(
        fs::metadata(&user_cr).unwrap().permissions().mode() & 0o777,
        0o600
    );
    create_skill_file(
        &user_dir.join("_global"),
        "org-rules",
        "Use when following org conventions.",
        Some("# Org Rules"),
    )
    .unwrap();

    // Project overrides `code-review` again -> Project shadows User and Builtin.
    create_skill_file(
        &proj_dir,
        "code-review",
        "Use when doing project-level review.",
        Some("# Project Review"),
    )
    .unwrap();

    let skills_cfg = SkillsConfig {
        global: vec!["conventional-commits".into()],
        disabled: vec!["lang-ts".into()],
        auto_detect_language: true,
    };
    let catalog = load_skill_catalog(Some(&user_dir), Some(&proj_dir), &skills_cfg).unwrap();
    let cr = &catalog["code-review"];
    assert_eq!(cr.tier, SkillTier::Project);
    assert_eq!(cr.shadowed_tiers, vec![SkillTier::Builtin, SkillTier::User]);
    assert!(catalog["org-rules"].is_global);
    assert!(catalog["conventional-commits"].is_global);
    assert!(catalog["lang-ts"].is_disabled);

    let roles = builtin_roles();
    let eff: Vec<String> =
        effective_skills_for_role(&roles["reviewer"], &catalog, &skills_cfg, Some(&repo_dir))
            .into_iter()
            .map(|s| s.name)
            .collect();
    assert!(eff.contains(&"org-rules".to_string()));
    assert!(eff.contains(&"conventional-commits".to_string()));
    assert!(eff.contains(&"code-review".to_string()));
    assert!(eff.contains(&"lang-rust".to_string()));
    assert!(!eff.contains(&"lang-ts".to_string()));

    // Language skills go only to roles that touch code (#548).
    let names = |role: &str| -> Vec<String> {
        effective_skills_for_role(&roles[role], &catalog, &skills_cfg, Some(&repo_dir))
            .into_iter()
            .map(|s| s.name)
            .collect()
    };
    assert!(names("coder").contains(&"lang-rust".to_string()));
    for role in ["docs", "brain", "researcher", "architect"] {
        assert!(
            !names(role).contains(&"lang-rust".to_string()),
            "{role} must not get language skills"
        );
    }

    // Materialize private session bundle (`0700` dir, `0600` files).
    let bundle_dir = root.join("session-skills");
    let eff_docs =
        effective_skills_for_role(&roles["reviewer"], &catalog, &skills_cfg, Some(&repo_dir));
    write_session_skills_bundle(&bundle_dir, &eff_docs).unwrap();
    assert_eq!(
        fs::metadata(&bundle_dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    let idx_path = bundle_dir.join("INDEX.md");
    assert_eq!(
        fs::metadata(&idx_path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(bundle_dir.join("code-review/SKILL.md").is_file());

    // Resetting project & user overrides restores built-in `code-review`.
    assert!(reset_or_delete_skill_dir(&proj_dir, "code-review").unwrap());
    assert!(reset_or_delete_skill_dir(&user_dir, "code-review").unwrap());
    let restored = load_skill_catalog(Some(&user_dir), Some(&proj_dir), &skills_cfg).unwrap();
    assert_eq!(restored["code-review"].tier, SkillTier::Builtin);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn parse_skill_md_rejects_missing_frontmatter_and_name_mismatch() {
    let p = Path::new("/tmp/foo/SKILL.md");
    assert!(parse_skill_md("foo", "# No frontmatter\n", p).is_err());
    assert!(
        parse_skill_md(
            "foo",
            "---\nname: bar\ndescription: Use when testing.\n---\n\n# Body\n",
            p
        )
        .is_err()
    );
    assert!(parse_skill_md("foo", "---\nname: foo\n---\n\n# Body\n", p).is_err());
    let ok = parse_skill_md(
        "foo",
        "---\nname: foo\ndescription: \"Use when testing.\"\n---\n\n# Body\n",
        p,
    )
    .unwrap();
    assert_eq!(ok.0, "foo");
    assert_eq!(ok.1, "Use when testing.");
}

#[test]
fn toml_role_and_skill_mutations_preserve_other_sections_and_0600_mode() {
    let root = temp_dir("toml-mut");
    let cfg_path = root.join("poimen").join("config.toml");
    write_private(&cfg_path, "schema_version = 1\n\n[tui]\nmouse = false\n");

    let role = RoleSpec {
        required_capabilities: Vec::new(),
        name: "qa".into(),
        vendor: "claude".into(),
        model: Some("sonnet".into()),
        fallback: vec!["codex".into()],
        must_differ_from: None,
        worktree: true,
        can_spawn: false,
        resource_role: RoleResourceTier::Worker,
        permission_ceiling: poimen_config::PermissionCeiling::Edit,
        read_only_default: false,
        skills: vec!["write-tests".into()],
        prompt: Some("Run QA suite".into()),
        builtin: false,
    };
    upsert_role_in_toml(&cfg_path, &role).unwrap();
    assert_eq!(
        fs::metadata(&cfg_path).unwrap().permissions().mode() & 0o777,
        0o600
    );

    let skills_after = mutate_role_skill_in_toml(&cfg_path, &role, "debug", true).unwrap();
    assert_eq!(skills_after, vec!["write-tests", "debug"]);

    let global_after =
        mutate_skills_list_in_toml(&cfg_path, "global", "conventional-commits", true).unwrap();
    assert_eq!(global_after, vec!["conventional-commits"]);

    // Verify existing `[tui]` survived and full config parses cleanly.
    let loaded = load(&root, None, current_uid(&root)).unwrap();
    assert!(!loaded.config.tui.mouse);
    assert_eq!(
        loaded.config.roles["qa"].skills,
        vec!["write-tests", "debug"]
    );
    assert_eq!(loaded.config.skills.global, vec!["conventional-commits"]);

    assert!(delete_role_in_toml(&cfg_path, "qa").unwrap());
    let reloaded = load(&root, None, current_uid(&root)).unwrap();
    assert!(!reloaded.config.roles.contains_key("qa"));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn catalog_refuses_linked_paths_special_files_and_oversized_skills() {
    use std::os::unix::fs::symlink;
    use std::os::unix::net::UnixListener;
    let root = temp_dir("limits");
    let config = root.join(".poimen");
    let skills = config.join("skills");
    let path = skills.join("demo");
    let file = path.join("SKILL.md");
    let outside = root.join("outside");
    create_skill_file(&outside, "demo", "safe", Some("untouched")).unwrap();
    let load = || load_skill_catalog(None, Some(&skills), &SkillsConfig::default());
    for (link, target) in [
        (&config, &outside),
        (&skills, &outside),
        (&path, &outside.join("demo")),
        (&file, &outside.join("demo/SKILL.md")),
    ] {
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        symlink(target, link).unwrap();
        assert!(load().is_err(), "{}", link.display());
        fs::remove_file(link).unwrap();
    }
    let socket = UnixListener::bind(&file).unwrap();
    assert!(load().is_err());
    drop(socket);
    fs::remove_file(&file).unwrap();
    let f = fs::File::create(&file).unwrap();
    f.set_len(1024 * 1024 * 1024).unwrap();
    assert!(load().unwrap_err().contains("byte limit"));
    assert!(create_skill_file(&skills, "demo", "long", Some(&"x".repeat(65536))).is_err());
    assert_eq!(fs::metadata(&file).unwrap().len(), 1024 * 1024 * 1024);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn project_cannot_publish_or_shadow_global_skills_or_undo_a_user_disable() {
    let root = temp_dir("global");
    let skills = root.join(".poimen/skills");
    let user = root.join("user");
    let cfg = SkillsConfig::default();
    let load = || load_skill_catalog(Some(&user), Some(&skills), &cfg);
    create_skill_file(&skills.join("_global"), "demo", "test", None).unwrap();
    assert!(load().unwrap_err().contains("_global"));
    fs::remove_dir_all(skills.join("_global")).unwrap();
    create_skill_file(&skills, "poimen-comms", "test", None).unwrap();
    assert!(load().unwrap_err().contains("cannot replace"));
    fs::remove_dir_all(skills.join("poimen-comms")).unwrap();
    create_skill_file(&skills, "write-tests", "project", None).unwrap();
    let declared = SkillsConfig {
        global: vec!["write-tests".into()],
        ..SkillsConfig::default()
    };
    assert!(
        load_skill_catalog(Some(&user), Some(&skills), &declared)
            .unwrap_err()
            .contains("cannot replace")
    );
    create_skill_file(&user.join("_global"), "private", "personal", None).unwrap();
    create_skill_file(&skills, "private", "project", None).unwrap();
    assert!(load().is_err());
    let user_config = "schema_version=1\n[skills]\ndisabled=['x']\nauto_detect_language=false\n";
    let resolve =
        |prj: &str| poimen_config::resolve(Some((user_config, "user")), Some((prj, "project")));
    assert!(resolve("schema_version=1\n[skills]\nglobal=['demo']").is_err());
    assert!(resolve("schema_version=1\n[skills]\nauto_detect_language=true").is_err());
    let resolved = resolve("schema_version=1\n[skills]\ndisabled=['y']").unwrap();
    assert_eq!(resolved.config.skills.disabled, vec!["y", "x"]);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn poimen_comms_and_orchestrate_document_remote_fleet_and_delegation() {
    let skills = builtin_skills();
    let comms = &skills["poimen-comms"];
    assert!(comms.is_global);
    let md = comms.to_markdown();
    assert!(
        md.len() < 32 * 1024,
        "poimen-comms must stay compact, got {} bytes",
        md.len()
    );
    for needle in [
        "poimen agent coord fleet",
        "poimen_fleet",
        "poimen agent coord delegate --machine",
        "poimen_delegate",
        "poimen agent coord remote-status",
        "poimen_remote_status",
        "poimen agent coord remote-cancel",
        "poimen_remote_cancel",
        "zero_quota",
        "poimen mesh quota",
    ] {
        assert!(
            comms.body.contains(needle),
            "poimen-comms missing remote delegation guidance: {needle}"
        );
    }

    let orch = &skills["poimen-orchestrate"];
    for needle in [
        "poimen agent coord fleet",
        "--machine",
        "remote-status",
        "remote-cancel",
        "zero_quota",
    ] {
        assert!(
            orch.body.contains(needle),
            "poimen-orchestrate missing remote delegation guidance: {needle}"
        );
    }
}
