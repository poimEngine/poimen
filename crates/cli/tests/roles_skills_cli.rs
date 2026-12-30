use serde_json::Value;
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "poimen-cli-roles-{label}-{}-{n}",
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

fn poimen_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_poimen"))
}

fn run_poimen(xdg: &PathBuf, cwd: &PathBuf, args: &[&str]) -> Output {
    Command::new(poimen_bin())
        .args(args)
        .current_dir(cwd)
        .env("XDG_CONFIG_HOME", xdg)
        .output()
        .expect("run poimen")
}

fn parse_stdout_json(out: &Output) -> Value {
    let text = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str(&text).unwrap_or_else(|e| {
        panic!(
            "invalid JSON on stdout ({e}):\nstdout: {text}\nstderr: {}",
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

#[test]
fn vendor_role_and_skill_cli_end_to_end() {
    let root = temp_dir("e2e");
    let xdg = root.join("xdg");
    let repo = root.join("repo");
    fs::create_dir_all(&xdg).unwrap();
    fs::create_dir_all(&repo).unwrap();
    fs::write(repo.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();

    // 1. vendor list -> 4 terminal built-ins and 2 ACP ones
    let out = run_poimen(&xdg, &repo, &["vendor", "list"]);
    assert_eq!(out.status.code(), Some(0));
    let v = parse_stdout_json(&out);
    assert_eq!(v["ok"], true);
    assert_eq!(v["vendors"].as_array().unwrap().len(), 6);

    // 2. role list -> 8 built-ins including `coder` with auto-detected `lang-rust`
    let out = run_poimen(&xdg, &repo, &["role", "list"]);
    assert_eq!(out.status.code(), Some(0));
    let r = parse_stdout_json(&out);
    let roles = r["roles"].as_array().unwrap();
    assert_eq!(roles.len(), 8);
    let coder = roles.iter().find(|x| x["name"] == "coder").unwrap();
    let eff: Vec<&str> = coder["effective_skills"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(eff.contains(&"lang-rust"), "expected lang-rust in {eff:?}");

    // 3. skill list -> 19 built-ins (including global `poimen-comms`, `poimen-control`, `poimen-events`)
    let out = run_poimen(&xdg, &repo, &["skill", "list"]);
    assert_eq!(out.status.code(), Some(0));
    let s = parse_stdout_json(&out);
    assert_eq!(s["skills"].as_array().unwrap().len(), 19);

    // 4. create a custom skill and attach it to a newly created custom role
    let out = run_poimen(
        &xdg,
        &repo,
        &[
            "skill",
            "create",
            "sql-safety",
            "--description",
            "Use when writing SQL queries or migrations.",
        ],
    );
    assert_eq!(out.status.code(), Some(0));
    let created_sk = parse_stdout_json(&out);
    assert_eq!(created_sk["skill"], "sql-safety");
    assert!(PathBuf::from(created_sk["path"].as_str().unwrap()).is_file());
    // A running agent keeps the copy it got at start (#550).
    assert_eq!(created_sk["takes_effect"], "next_start");

    let out = run_poimen(
        &xdg,
        &repo,
        &[
            "role",
            "create",
            "db-migrator",
            "--vendor",
            "claude",
            "--worktree",
            "--skill",
            "sql-safety,write-tests",
        ],
    );
    assert_eq!(out.status.code(), Some(0));

    // 5. attach another skill via `skill attach` and mark a skill global
    let out = run_poimen(
        &xdg,
        &repo,
        &[
            "skill",
            "attach",
            "security-review",
            "--role",
            "db-migrator",
        ],
    );
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(parse_stdout_json(&out)["takes_effect"], "next_start");

    let out = run_poimen(&xdg, &repo, &["skill", "global", "conventional-commits"]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(parse_stdout_json(&out)["takes_effect"], "next_start");

    // 6. explain shows winning tier + attached roles
    let out = run_poimen(&xdg, &repo, &["skill", "explain", "sql-safety"]);
    assert_eq!(out.status.code(), Some(0));
    let exp = parse_stdout_json(&out);
    assert_eq!(exp["winning_tier"], "user");
    assert_eq!(exp["attached_roles"], serde_json::json!(["db-migrator"]));

    // 7. config check passes cleanly with custom role + custom skill
    let out = run_poimen(&xdg, &repo, &["config", "check"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "config check stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 8. override built-in `code-review`, check tier == user, then reset back to built-in
    let out = run_poimen(
        &xdg,
        &repo,
        &[
            "skill",
            "create",
            "code-review",
            "--description",
            "Use when running custom review.",
        ],
    );
    assert_eq!(out.status.code(), Some(0));
    let out = run_poimen(&xdg, &repo, &["skill", "explain", "code-review"]);
    let exp_cr = parse_stdout_json(&out);
    assert_eq!(exp_cr["winning_tier"], "user");
    assert_eq!(exp_cr["shadowed_tiers"], serde_json::json!(["built-in"]));

    let out = run_poimen(&xdg, &repo, &["skill", "reset", "code-review"]);
    assert_eq!(out.status.code(), Some(0));
    let out = run_poimen(&xdg, &repo, &["skill", "explain", "code-review"]);
    let exp_cr_after = parse_stdout_json(&out);
    assert_eq!(exp_cr_after["winning_tier"], "built-in");

    // 9. role export & import round-trip, then role delete removes custom role cleanly
    let export_file = root.join("db-migrator.toml");
    let out = run_poimen(
        &xdg,
        &repo,
        &[
            "role",
            "export",
            "db-migrator",
            "--out",
            &export_file.display().to_string(),
        ],
    );
    assert_eq!(out.status.code(), Some(0));
    assert!(export_file.is_file());

    let out = run_poimen(&xdg, &repo, &["role", "delete", "db-migrator"]);
    assert_eq!(out.status.code(), Some(0));
    let del = parse_stdout_json(&out);
    assert_eq!(del["removed"], true);

    let out = run_poimen(
        &xdg,
        &repo,
        &["role", "import", &export_file.display().to_string()],
    );
    assert_eq!(out.status.code(), Some(0));
    let imp = parse_stdout_json(&out);
    assert_eq!(imp["imported"], serde_json::json!(["db-migrator"]));
    let _ = run_poimen(&xdg, &repo, &["role", "delete", "db-migrator"]);

    // 10. creating a role with an unknown skill returns exit code 1 with JSON error
    let out = run_poimen(
        &xdg,
        &repo,
        &["role", "create", "broken", "--skill", "does-not-exist"],
    );
    assert_eq!(out.status.code(), Some(1));
    let err_json: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(err_json["ok"], false);
    assert_eq!(err_json["error"]["code"], "unknown_skill");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn import_reviews_the_whole_batch_against_all_config_layers() {
    let root = temp_dir("reviews");
    let cli = |args: &[&str]| run_poimen(&root, &root, args);
    let path = root.join("poimen/config.toml");
    let file = root.join("team.toml");
    let save = |spec: &str| {
        fs::write(
            &file,
            format!("schema_version=1\n[roles.local]\nvendor='simulator'\n[roles.safe]\n{spec}\n"),
        )
        .unwrap()
    };
    save("permission_ceiling='ask'\nread_only_default=true\nworktree=true");
    let import = ["role", "import", "team.toml"];
    assert_eq!(parse_stdout_json(&cli(&import))["status"], "saved");
    let before = fs::read(&path).unwrap();
    for spec in [
        "permission_ceiling='full'",
        "can_spawn=true",
        "resource_role='lead'",
        "worktree=false",
        "skills=['unknown']",
        "vendor='ghost'",
    ] {
        save(spec);
        let out = cli(&import);
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        assert_eq!(fs::read(&path).unwrap(), before);
    }
    save("permission_ceiling='deny'\nread_only_default=true\nworktree=true");
    let waiting = parse_stdout_json(&cli(&import));
    assert_eq!(waiting["status"], "waiting");
    assert!(waiting["lines"].to_string().contains("safe  user -> user"));
    assert_eq!(fs::read(&path).unwrap(), before);
    let accept = [
        "role",
        "import",
        "team.toml",
        "--accept",
        waiting["receipt"].as_str().unwrap(),
    ];
    fs::write(
        &path,
        [before.clone(), b"\n# intervening change\n".to_vec()].concat(),
    )
    .unwrap();
    assert_eq!(cli(&accept).status.code(), Some(1));
    fs::write(&path, &before).unwrap();
    assert_eq!(parse_stdout_json(&cli(&accept))["status"], "saved");
    assert_eq!(
        parse_stdout_json(&cli(&["role", "show", "safe"]))["role"]["permission_ceiling"],
        "deny"
    );
    fs::write(
        &file,
        "schema_version=1\n[roles.other]\nvendor='simulator'\n[roles.danger]\ncan_spawn=true\n",
    )
    .unwrap();
    assert_eq!(cli(&import).status.code(), Some(1));
    assert!(!fs::read_to_string(&path).unwrap().contains("other"));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn skills_and_typed_patterns_share_explicit_review_without_a_daemon() {
    let root = temp_dir("catalog");
    let run = |args: &[&str]| run_poimen(&root, &root, args);
    let ok = |args: &[&str]| {
        let out = run(args);
        assert!(out.status.success(), "{args:?} {out:?}");
        parse_stdout_json(&out)
    };
    let apply = |args: &[&str]| {
        let preview = ok(args);
        assert_eq!(preview["status"], "waiting");
        let mut accept = args.to_vec();
        accept.extend(["--accept", preview["receipt"].as_str().unwrap()]);
        assert_eq!(ok(&accept)["status"], "saved");
        preview["lines"].to_string()
    };
    let list = ok(&["catalog", "list"]);
    // 3 ordered built-ins + 10 Poimen A20 templates + 8 Shepherd topologies/recipes = 21.
    assert_eq!(list["lines"].as_array().unwrap().len(), 21);
    for line in list["lines"].as_array().unwrap() {
        if let Some(name) = line.as_str().unwrap().strip_prefix('@') {
            let name = name.split_whitespace().next().unwrap();
            ok(&[
                "pattern",
                "plan",
                &format!("@{name}"),
                "--revision",
                "abc",
                "--",
                "Audit",
            ]);
        }
    }
    ok(&["catalog", "export", "skill", "debug", "example.md"]);
    let command = ["catalog", "import", "skill", "debug", "example.md"];
    let receipt = ok(&command);
    fs::write(
        root.join("example.md"),
        "---\nname: debug\ndescription: review\n---\nnew body",
    )
    .unwrap();
    let mut stale = command.to_vec();
    stale.extend(["--accept", receipt["receipt"].as_str().unwrap()]);
    assert_eq!(run(&stale).status.code(), Some(1));
    assert!(!root.join("poimen").exists());
    assert!(apply(&command).contains("user > built-in"));
    assert!(
        apply(&[
            "catalog",
            "import",
            "skill",
            "debug",
            "example.md",
            "--project"
        ])
        .contains("project > user > built-in")
    );
    assert!(apply(&["catalog", "copy", "role", "tester", "qa"]).contains("qa"));
    ok(&["skill", "attach", "debug", "--role", "qa"]);
    apply(&["catalog", "copy", "pattern", "tests-first", "my-test"]);
    apply(&["catalog", "assign", "my-test", "red", "qa"]);
    let export = ["catalog", "export", "pattern", "my-test", "team.json"];
    ok(&export);
    assert_eq!(run(&export).status.code(), Some(1));
    let graph = fs::read_to_string(root.join("team.json")).unwrap();
    assert!(graph.contains("\"role\":\"qa\"") && !graph.contains("prompt"));
    let import = ["catalog", "import", "pattern", "qa", "team.json"];
    apply(&import);
    ok(&["pattern", "plan", "@qa", "--revision", "abc", "--", "Test"]);
    for bad in [
        graph.replace("\"qa\"", "\"unknown\""),
        graph.replacen('{', "{\"can_spawn\":true,", 1),
    ] {
        fs::write(root.join("team.json"), bad).unwrap();
        assert_eq!(run(&import).status.code(), Some(1));
    }
    assert_eq!(
        run(&["catalog", "copy", "pattern", "tests-first", "../other"])
            .status
            .code(),
        Some(1)
    );
    assert_eq!(run(&["catalog", "assign"]).status.code(), Some(2));
    fs::remove_dir_all(root).unwrap();
}
