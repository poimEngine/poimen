//! 3-tier Skills catalog (`project > user > built-in`), frontmatter validation, language auto-detection,
//! and atomic `0600` skill authoring.

use crate::roles::{RoleSpec, load_or_init_toml_table, save_toml_table_private};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// Priority tier of a skill definition (`Project` overrides `User`, which overrides `Builtin`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SkillTier {
    Builtin,
    User,
    Project,
}

impl SkillTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Builtin => "built-in",
            Self::User => "user",
            Self::Project => "project",
        }
    }
}

/// Configuration knobs under `[skills]` in `config.toml` / `init.lua`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillsConfig {
    pub global: Vec<String>,
    pub disabled: Vec<String>,
    pub auto_detect_language: bool,
}

impl Default for SkillsConfig {
    fn default() -> Self {
        Self {
            global: Vec::new(),
            disabled: Vec::new(),
            auto_detect_language: true,
        }
    }
}

/// One resolved skill in the catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillDoc {
    pub name: String,
    pub description: String,
    pub body: String,
    pub tier: SkillTier,
    pub path: Option<PathBuf>,
    pub shadowed_tiers: Vec<SkillTier>,
    pub is_global: bool,
    pub is_disabled: bool,
}

impl SkillDoc {
    /// Render full `SKILL.md` markdown with YAML frontmatter.
    pub fn to_markdown(&self) -> String {
        format!(
            "---\nname: {}\ndescription: {}\n---\n\n{}\n",
            self.name,
            self.description,
            self.body.trim()
        )
    }
}

/// Validate a skill or role slug (`1..=64` ASCII lowercase/digits/`-`/`_`).
pub fn validate_slug(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > 64 {
        return Err(format!("invalid name {name:?}: must be 1..=64 characters"));
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(format!(
            "invalid name {name:?}: use only letters, digits, '-' or '_'"
        ));
    }
    Ok(())
}

/// Built-in skills shipped inside the `poimen` binary (protected from deletion and always restorable).
pub fn builtin_skills() -> BTreeMap<String, SkillDoc> {
    let entries: &[(&str, &str, &str)] = &[
        (
            "plan-tasks",
            "Use when breaking a feature or issue into independent subtasks with clear acceptance criteria.",
            "# Plan Tasks\n\n- Inspect existing architecture, tests, and open PRs first.\n- Split work into small, independently verifiable subtasks with explicit files and verification commands.\n- Call out assumptions, risks, and dependencies before coding.",
        ),
        (
            "implement-task",
            "Use when implementing focused code changes inside an isolated worktree.",
            "# Implement Task\n\n- Follow existing crate boundaries and project conventions.\n- Keep diffs small and cohesive; avoid unrelated refactors.\n- Run formatter, linter, and targeted tests before finishing.",
        ),
        (
            "code-review",
            "Use when reviewing a diff or PR for correctness, regressions, edge cases, and missing tests.",
            "# Code Review\n\n- Prioritize correctness, regressions, data integrity, and missing tests.\n- Cite exact file and line evidence for every finding.\n- Distinguish blocking defects from optional suggestions; conclude with APPROVE or REQUEST_CHANGES.",
        ),
        (
            "security-review",
            "Use when auditing secrets handling, input validation, file permissions, process boundaries, or network transport.",
            "# Security Review\n\n- Verify private permissions (`0700` dirs, `0600` files) and symlink safety.\n- Check for command injection, untrusted env vars, and open public binds.\n- Never leak secrets, tokens, or private user data in logs or commits.",
        ),
        (
            "write-tests",
            "Use when adding unit, integration, or regression tests for new behavior or bug fixes.",
            "# Write Tests\n\n- Cover happy paths, boundary values, error handling, and concurrency/idempotency where relevant.\n- Prefer deterministic fixtures and real integration boundaries over brittle mocks.\n- Always execute tests and verify exact pass output.",
        ),
        (
            "debug",
            "Use when investigating a bug, flaky test, panic, or unexpected runtime behavior.",
            "# Debug\n\n- Reproduce reliably before changing code.\n- Isolate root cause with minimal instrumentation or targeted tests.\n- Add a regression test proving the bug fails before the fix and passes after.",
        ),
        (
            "conventional-commits",
            "Use when formatting Git commit messages and pull request titles.",
            "# Conventional Commits\n\n- Use `<type>(<scope>): <imperative summary>` in English (e.g. `feat(tui): ...`, `fix(holder): ...`).\n- Stage explicit file paths only and inspect `git diff --cached` before committing.",
        ),
        (
            "pr-workflow",
            "Use when preparing a branch, pull request, CI check, and merge.",
            "# PR Workflow\n\n- Work in an isolated git worktree per issue.\n- Link the issue (`Closes #<N>`) and report exact local verification commands and results.\n- Wait for CI green before merging and clean up the worktree afterward.",
        ),
        (
            "docs-lookup",
            "Use when verifying API behavior, flags, or library semantics before making assumptions.",
            "# Docs Lookup\n\n- Inspect the exact crate version, source files, and protocol contracts in the repository.\n- Never guess CLI flags, serde wire formats, or configuration keys without checking source.",
        ),
        (
            "manual-sync",
            "Use when user-facing CLI commands, TUI keybindings, or config options change.",
            "# Manual Sync\n\n- Update `docs/manual/README.md` alongside every user-facing PR.\n- Mirror changes into the shared knowledge vault and keep examples verified against `--help`.",
        ),
        (
            "lang-rust",
            "Use when editing Rust crates, Cargo workspaces, traits, or async/threaded runtime code.",
            "# Rust Conventions\n\n- Run `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets --locked -- -D warnings`, and `cargo test --workspace --locked`.\n- Respect workspace dependency boundaries (`scripts/check-deps.py`) and avoid unnecessary `unsafe` or new dependencies.",
        ),
        (
            "lang-ts",
            "Use when editing TypeScript, JavaScript, or Node/Bun packages.",
            "# TypeScript Conventions\n\n- Preserve strict typing (`no any` leaks), run typecheck and unit tests, and keep bundle/runtime footprint minimal.",
        ),
        (
            "lang-python",
            "Use when editing Python scripts, services, or tooling.",
            "# Python Conventions\n\n- Use explicit type annotations, handle subprocess/IO errors cleanly, and avoid mutating global environment state.",
        ),
        (
            "lang-go",
            "Use when editing Go modules, packages, or tests.",
            "# Go Conventions\n\n- Run `go vet ./...` and `go test -race ./...`; keep error wrapping explicit and context cancellation clean.",
        ),
        (
            "poimen-bus",
            "Use when coordinating with peer agents over Poimen's durable message bus and waits.",
            "# Poimen Agent Bus\n\n- Use `poimen agent send --from $POIMEN_PANE_ID --workspace $POIMEN_WORKSPACE_ID --kind <brief|update|deliverable|question> <payload>`.\n- Read unread messages with `poimen agent inbox --current --unread` and confirm with `poimen agent ack <ID> --current`.\n- Track blocking dependencies with `poimen agent register-wait` and `resolve-wait`.",
        ),
        (
            "poimen-orchestrate",
            "Use when spawning, inspecting, or coordinating panes and agents via the Poimen JSON CLI.",
            "# Poimen Orchestration\n\n- Inspect topology via `poimen workspace list`, `poimen tab list`, and `poimen pane list`.\n- Launch role-based agents with `poimen spawn <role> <task>` or raw panes via `poimen pane split --no-focus`.\n- Check exit codes strictly: `0` ok JSON stdout, `1` runtime error JSON stderr, `2` usage error.",
        ),
    ];

    let mut map = BTreeMap::new();
    for &(name, description, body) in entries {
        map.insert(
            name.to_string(),
            SkillDoc {
                name: name.to_string(),
                description: description.to_string(),
                body: body.to_string(),
                tier: SkillTier::Builtin,
                path: None,
                shadowed_tiers: Vec::new(),
                is_global: false,
                is_disabled: false,
            },
        );
    }
    map
}

/// Detect repository language skills automatically based on manifest files present in `repo_dir`.
pub fn detect_repo_language_skills(repo_dir: &Path) -> Vec<&'static str> {
    let mut found = Vec::new();
    if repo_dir.join("Cargo.toml").is_file() {
        found.push("lang-rust");
    }
    if repo_dir.join("package.json").is_file() || repo_dir.join("tsconfig.json").is_file() {
        found.push("lang-ts");
    }
    if repo_dir.join("pyproject.toml").is_file() || repo_dir.join("requirements.txt").is_file() {
        found.push("lang-python");
    }
    if repo_dir.join("go.mod").is_file() {
        found.push("lang-go");
    }
    found
}

/// Parse and validate a `SKILL.md` document whose folder name is `folder_name`.
pub fn parse_skill_md(
    folder_name: &str,
    raw: &str,
    path: &Path,
) -> Result<(String, String, String), String> {
    let normalized = raw.replace("\r\n", "\n");
    let Some(rest) = normalized.strip_prefix("---\n") else {
        return Err(format!(
            "{}: missing YAML frontmatter starting with `---`",
            path.display()
        ));
    };
    let Some((front, body)) = rest.split_once("\n---\n") else {
        return Err(format!(
            "{}: unterminated YAML frontmatter (expected closing `---`)",
            path.display()
        ));
    };

    let mut name: Option<String> = None;
    let mut description: Option<String> = None;
    for line in front.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(v) = trimmed.strip_prefix("name:") {
            name = Some(unquote_yaml(v.trim()));
        } else if let Some(v) = trimmed.strip_prefix("description:") {
            description = Some(unquote_yaml(v.trim()));
        }
    }

    let name = name.ok_or_else(|| format!("{}: frontmatter missing `name`", path.display()))?;
    validate_slug(&name).map_err(|e| format!("{}: {e}", path.display()))?;
    if name != folder_name {
        return Err(format!(
            "{}: frontmatter name {:?} does not match folder name {:?}",
            path.display(),
            name,
            folder_name
        ));
    }
    let description = description.filter(|d| !d.is_empty()).ok_or_else(|| {
        format!(
            "{}: frontmatter missing non-empty `description`",
            path.display()
        )
    })?;
    Ok((name, description, body.trim().to_string()))
}

fn unquote_yaml(s: &str) -> String {
    if (s.starts_with('"') && s.ends_with('"') && s.len() >= 2)
        || (s.starts_with('\'') && s.ends_with('\'') && s.len() >= 2)
    {
        s[1..s.len() - 1].to_string()
    } else {
        s.to_string()
    }
}

fn overlay_skills_dir(
    dir: &Path,
    tier: SkillTier,
    force_global: bool,
    catalog: &mut BTreeMap<String, SkillDoc>,
) -> Result<(), String> {
    if !dir.is_dir() {
        return Ok(());
    }
    let entries =
        fs::read_dir(dir).map_err(|e| format!("cannot read skills dir {}: {e}", dir.display()))?;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(folder_name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if folder_name == "_global" && !force_global {
            overlay_skills_dir(&path, tier, true, catalog)?;
            continue;
        }
        let skill_file = path.join("SKILL.md");
        if !skill_file.is_file() {
            continue;
        }
        let raw = fs::read_to_string(&skill_file)
            .map_err(|e| format!("cannot read {}: {e}", skill_file.display()))?;
        let (name, description, body) = parse_skill_md(folder_name, &raw, &skill_file)?;
        let mut shadowed = Vec::new();
        let mut was_global = force_global;
        if let Some(prev) = catalog.get(&name) {
            shadowed = prev.shadowed_tiers.clone();
            shadowed.push(prev.tier);
            was_global = was_global || prev.is_global;
        }
        catalog.insert(
            name.clone(),
            SkillDoc {
                name,
                description,
                body,
                tier,
                path: Some(skill_file),
                shadowed_tiers: shadowed,
                is_global: was_global,
                is_disabled: false,
            },
        );
    }
    Ok(())
}

/// Default user skills directory (`<config_root>/poimen/skills`).
pub fn user_skills_dir(config_root: &Path) -> PathBuf {
    config_root.join("poimen").join("skills")
}

/// Default project skills directory (`<repo>/.poimen/skills`).
pub fn project_skills_dir(repo_dir: &Path) -> PathBuf {
    repo_dir.join(".poimen").join("skills")
}

/// Load the full 3-tier skills catalog (`project > user > built-in`) and apply `global`/`disabled` config.
pub fn load_skill_catalog(
    user_dir: Option<&Path>,
    project_dir: Option<&Path>,
    skills_cfg: &SkillsConfig,
) -> Result<BTreeMap<String, SkillDoc>, String> {
    let mut catalog = builtin_skills();
    if let Some(ud) = user_dir {
        overlay_skills_dir(ud, SkillTier::User, false, &mut catalog)?;
    }
    if let Some(pd) = project_dir {
        overlay_skills_dir(pd, SkillTier::Project, false, &mut catalog)?;
    }
    let global_set: BTreeSet<&str> = skills_cfg.global.iter().map(String::as_str).collect();
    let disabled_set: BTreeSet<&str> = skills_cfg.disabled.iter().map(String::as_str).collect();
    for (name, doc) in &mut catalog {
        if global_set.contains(name.as_str()) {
            doc.is_global = true;
        }
        if disabled_set.contains(name.as_str()) {
            doc.is_disabled = true;
        }
    }
    Ok(catalog)
}

/// Compute the effective skills installed for a newly spawned agent with `role`.
pub fn effective_skills_for_role(
    role: &RoleSpec,
    catalog: &BTreeMap<String, SkillDoc>,
    skills_cfg: &SkillsConfig,
    repo_dir: Option<&Path>,
) -> Vec<SkillDoc> {
    let mut ordered_names: Vec<String> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut push = |name: &str| {
        if seen.insert(name.to_string()) {
            ordered_names.push(name.to_string());
        }
    };

    for (name, doc) in catalog {
        if doc.is_global {
            push(name);
        }
    }
    for name in &role.skills {
        push(name);
    }
    if skills_cfg.auto_detect_language
        && let Some(dir) = repo_dir
    {
        for lang_skill in detect_repo_language_skills(dir) {
            push(lang_skill);
        }
    }

    ordered_names
        .into_iter()
        .filter_map(|name| catalog.get(&name).filter(|d| !d.is_disabled).cloned())
        .collect()
}

/// Create `<base_skills_dir>/<name>/SKILL.md` with private `0700`/`0600` permissions.
pub fn create_skill_file(
    base_skills_dir: &Path,
    name: &str,
    description: &str,
    body: Option<&str>,
) -> io::Result<PathBuf> {
    validate_slug(name).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let desc = if description.trim().is_empty() {
        format!("Use when applying {name} conventions.")
    } else {
        description.trim().to_string()
    };
    let skill_dir = base_skills_dir.join(name);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&skill_dir)?;
    fs::set_permissions(&skill_dir, fs::Permissions::from_mode(0o700))?;

    let body_text = body
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            format!("# {name}\n\n- Add concise, verifiable rules for agents using this skill.\n")
        });
    let doc = SkillDoc {
        name: name.to_string(),
        description: desc,
        body: body_text,
        tier: SkillTier::User,
        path: None,
        shadowed_tiers: Vec::new(),
        is_global: false,
        is_disabled: false,
    };

    let skill_path = skill_dir.join("SKILL.md");
    let tmp = skill_dir.join("SKILL.md.tmp");
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
    f.write_all(doc.to_markdown().as_bytes())?;
    f.sync_all()?;
    drop(f);
    fs::rename(&tmp, &skill_path)?;
    Ok(skill_path)
}

/// Remove a user/project skill folder on disk (restoring a built-in if one exists).
pub fn reset_or_delete_skill_dir(skills_dir: &Path, name: &str) -> io::Result<bool> {
    validate_slug(name).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let mut removed = false;
    for candidate in [skills_dir.join(name), skills_dir.join("_global").join(name)] {
        if candidate.is_dir() {
            fs::remove_dir_all(&candidate)?;
            removed = true;
        }
    }
    Ok(removed)
}

/// Add or remove `skill` in `[skills].global` or `[skills].disabled` inside `config.toml` (`0600`).
pub fn mutate_skills_list_in_toml(
    config_path: &Path,
    field: &str,
    skill: &str,
    add: bool,
) -> io::Result<Vec<String>> {
    let mut root = load_or_init_toml_table(config_path)?;
    let skills_tbl = root
        .entry("skills".to_string())
        .or_insert_with(|| toml::Value::Table(toml::Table::new()))
        .as_table_mut()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "[skills] must be a table"))?;

    let mut items: Vec<String> = skills_tbl
        .get(field)
        .and_then(toml::Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(toml::Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

    if add {
        if !items.iter().any(|s| s == skill) {
            items.push(skill.to_string());
        }
    } else {
        items.retain(|s| s != skill);
    }

    skills_tbl.insert(
        field.to_string(),
        toml::Value::Array(items.iter().cloned().map(toml::Value::String).collect()),
    );
    save_toml_table_private(config_path, &root)?;
    Ok(items)
}

/// Materialize `skills` into a private `0700` session bundle directory (`<dir>/<name>/SKILL.md` + `INDEX.md`).
pub fn write_session_skills_bundle(bundle_dir: &Path, skills: &[SkillDoc]) -> io::Result<PathBuf> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(bundle_dir)?;
    fs::set_permissions(bundle_dir, fs::Permissions::from_mode(0o700))?;

    let mut index = String::from("# Active Poimen Skills\n\n");
    for sk in skills {
        let sub = bundle_dir.join(&sk.name);
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&sub)?;
        fs::set_permissions(&sub, fs::Permissions::from_mode(0o700))?;
        let file = sub.join("SKILL.md");
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&file)?;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600))?;
        f.write_all(sk.to_markdown().as_bytes())?;
        f.sync_all()?;
        index.push_str(&format!(
            "- **{}** ({}): {}\n",
            sk.name,
            sk.tier.as_str(),
            sk.description
        ));
    }

    let index_path = bundle_dir.join("INDEX.md");
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&index_path)?;
    fs::set_permissions(&index_path, fs::Permissions::from_mode(0o600))?;
    f.write_all(index.as_bytes())?;
    f.sync_all()?;
    Ok(bundle_dir.to_path_buf())
}
