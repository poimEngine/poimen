//! 3-tier Skills catalog (`project > user > built-in`), frontmatter validation, language auto-detection,
//! and atomic `0600` skill authoring.

use crate::load::{private_directory, read_limited, write_private};
use crate::roles::{RoleSpec, load_or_init_toml_table, save_toml_table_private};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;

pub(crate) const MAX_SKILL_BYTES: u64 = 64 * 1024;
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
            "# Code Review\n\n\
## Checklist\n\
- **Correctness:** Verify both normal paths and edge cases (empty, zero, boundaries, limits), explicit error handling, concurrency/locks, resource cleanup, and backward compatibility.\n\
- **Readability:** Clear names, single-purpose functions, no dead code or leftover debug prints, comments explaining *why*.\n\
- **Tests:** Every new behavior and bug fix has a deterministic test that fails when the logic is broken.\n\
- **Performance:** Watch for accidental O(n^2), N+1 queries, or unbounded memory growth.\n\
- **Scope:** Keep diffs tightly focused; avoid unrelated refactors or unjustified dependencies.\n\n\
Cite exact file and line evidence for every finding, distinguish blocking defects from optional suggestions, and conclude with `APPROVE` or `REQUEST_CHANGES`.",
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
            "poimen-comms",
            "Global agent protocol guide: discover yourself and peer agents, inspect topology/worktrees/machines/fleet, coordinate over Poimen's durable bus and waits, and delegate locally or across connected machines.",
            "# Poimen Agent Communication & Discovery Protocol\n\n\
You are running inside a managed **Poimen** pane. Every `poimen` CLI command automatically connects to your daemon via `$POIMEN_SOCKET` and returns structured JSON (exit `0` ok stdout, `1` runtime error JSON stderr, `2` usage error).\n\n\
## 1. Know Yourself & Discover Peer Agents\n\
- Discovery hints injected by Poimen (never proof of permission): `POIMEN_ENV`, `POIMEN_MACHINE_ID`, `POIMEN_WORKSPACE_ID`, `POIMEN_TAB_ID`, `POIMEN_PANE_ID`, `POIMEN_SOCKET`, plus role metadata `POIMEN_AGENT_NAME`, `POIMEN_ROLE`, `POIMEN_VENDOR`, `POIMEN_MODEL`, `POIMEN_RESOURCE_ROLE`, `POIMEN_PERMISSION_CEILING`, `POIMEN_READ_ONLY`, `POIMEN_SKILLS_DIR`, `POIMEN_WORKTREE`.\n\
- **Single-shot situational awareness:** `poimen agent whoami` — returns your identity, pane/tab/workspace/worktree, other registered agents in your workspace, unread inbox count, active waits and current skill selection.\n\
- **Find where other agents are:** `poimen agent list` (shows each agent's `name`, `role`, `provider`, `workspace`, `tab`, `pane`, `state`, and `worktree_path`).\n\
- **Inspect topology & hosts:** `poimen workspace list`, `poimen tab list`, `poimen pane list`, `poimen machine list`, `poimen role list`, `poimen pattern list`.\n\n\
## 2. Durable Inter-Agent Message Bus (`send` / `inbox` / `ack`)\n\
- **Direct message (by agent name or pane ID):**\n  `poimen agent send --to <agent-name|pane-id> --kind <brief|update|deliverable|question> \"<payload>\"`\n\
- **Workspace broadcast (all peers in your workspace — omit `--to`):**\n  `poimen agent send --kind update \"<payload>\"`\n\
- **Check unread messages:**\n  `poimen agent inbox --current --unread`\n\
- **Acknowledge every processed message:**\n  `poimen agent ack <MSG_ID> --current`\n\
- Message kinds: `brief` (assignment), `update` (progress), `deliverable` (finished artifact/branch/commit/test result), `question` (needs input), `system` (runtime event).\n\n\
## 3. Explicit Blocking Waits (`register-wait` / `resolve-wait`)\n\
- When waiting on one or more peers, register a durable wait so peers and the operator TUI (`[blocked]` / `!`) see it:\n  `poimen agent register-wait --await <agent-or-pane>[,...] --reason \"<what you need>\"`\n\
- Inspect waits: `poimen agent waits --workspace $POIMEN_WORKSPACE_ID`.\n\
- Always resolve or cancel once unblocked: `poimen agent resolve-wait <WAIT_ID> --summary \"<result>\"` or `poimen agent cancel-wait <WAIT_ID> --reason \"<why>\"`.\n\n\
## 4. Non-Intrusive Peer Reading & Safe Prompting\n\
- Read a peer's terminal safely without interrupting them: `poimen agent read <agent-name|pane-id> --mode visible --lines 40` (or `--mode recent`).\n\
- Wait for a peer milestone: `poimen agent wait <agent-name|pane-id> --until \"<TEXT>\" --timeout-ms 10000`.\n\
- Send a prompt safely (aborts with `agent_blocked` if the peer is at an approval prompt): `poimen agent prompt <agent-name|pane-id> \"<text>\" [--wait --until \"<marker>\"]`.\n\n\
## 5. Coordination & Safety Boundaries\n\
- Honor `POIMEN_PERMISSION_CEILING` (`deny|ask|edit|full`) and `POIMEN_READ_ONLY` (`1` = strictly read-only, never mutate repo files).\n\
- Never edit another agent's `worktree_path`; hand off commits/branches via `deliverable` bus messages.\n\
- When your branch is ready for review, suggest its pull request with `poimen pr propose --title \"<title>\" --description-file -` (description on stdin). Only the operator can publish it.\n\
- Run `poimen agent coord identity` and `poimen agent coord capacity`. If authorized, request a child with `poimen agent coord delegate --role tester --name checks --task \"Run tests\"`. Never create raw panes to bypass a refusal.\n\
- Agree on a unique result key. The worker runs `poimen agent coord deliver --target lead --key test-42 --payload \"passed\"`. The recipient runs `poimen agent coord wait --target checks --key test-42 --timeout-ms 2000`. Use `read` with the same target and key to retrieve the result. A pending wait survives a timeout. A delivery still needs review.\n\
- For a verified result, agree on `--key`, `--input-revision` and `--format` (text, json object or table/v1). The recipient uses `poimen agent coord expect --target checks` with those fields. The producer uses `poimen agent coord submit --target lead` with the same fields, `--payload` and `--sha256` (lowercase hex digest of the exact UTF-8 bytes). Check `artifact_ref`. Never downgrade a rejected result to a plain delivery or a manual wait. Avoid circular waits.\n\
- For a local MCP client start `poimen mcp` over stdio in this agent session. The tools use the same operation names prefixed with `poimen_`.\n\n\
## 6. Multi-Machine Fleet & Remote Delegation\n\
- **Inspect connected machines and local offered quotas (read-only):** `poimen agent coord fleet` (MCP: `poimen_fleet`) returns `network_enabled`, `local_id`, connected `machines` (`id`, `state`, `transport`, `rtt_ms`, memory/sessions), and `local_offered_quotas`. Use an online peer's hex ID (or unique prefix of >= 4 hex chars) as `--machine`.\n\
- **Delegate to another machine (only when `can_spawn` is true and not read-only):**\n  `poimen agent coord delegate --machine <PEER_ID_OR_PREFIX> --role <ROLE> --name <NAME> --task \"<TASK>\" [--memory-mib <MIB>]` (MCP: `poimen_delegate`). Returns `assignment_uid`, `attempt_uid`, `fence`, `machine`, and `session`.\n\
- **Poll remote progress and fetch SHA-256 verified result (with automatic idempotent `ack_result`):**\n  `poimen agent coord remote-status --assignment-uid <UUID>` (MCP: `poimen_remote_status`).\n\
- **Cancel a running remote assignment cleanly:**\n  `poimen agent coord remote-cancel --assignment-uid <UUID> [--reason \"<WHY>\"]` (MCP: `poimen_remote_cancel`).\n\
- **Quota and security boundaries across machines:**\n\
  - Every target machine offers **zero quota by default** (`zero_quota`) until its human operator explicitly grants capacity with `poimen mesh quota <PEER> <MIB> <SESSIONS>`. Agents cannot run `poimen mesh grant`, `mesh quota`, or `mesh revoke`.\n\
  - Remote workers run in an isolated private directory (`0700`) with `can_spawn = false` and permission ceilings intersected (never escalated); local secrets and credentials are never forwarded.\n\
  - Each workspace only sees and cancels its own remote assignments. Never try to bypass `zero_quota`, `quota_memory`, or `quota_sessions` via raw SSH or raw panes; report the refusal to the user so they can adjust quota.",
        ),
        (
            "poimen-bus",
            "Use when coordinating with peer agents over Poimen's durable message bus and waits.",
            "# Poimen Agent Bus\n\n- Discover peers first with `poimen agent whoami` or `poimen agent list`.\n- Send direct messages by agent name or pane ID: `poimen agent send --to <agent|pane> --kind <brief|update|deliverable|question> \"<payload>\"` (omit `--to` to broadcast to the workspace).\n- Read unread messages with `poimen agent inbox --current --unread` and confirm every processed message with `poimen agent ack <ID> --current`.\n- Track blocking dependencies with `poimen agent register-wait --await <agent|pane> --reason \"...\"` and finish with `resolve-wait` or `cancel-wait`.",
        ),
        (
            "poimen-orchestrate",
            "Use when spawning, inspecting, or coordinating local or remote panes, patterns, and agents via the Poimen JSON CLI.",
            "# Poimen Orchestration\n\n\
- Inspect topology and peers via `poimen agent whoami`, `poimen agent list`, `poimen workspace list`, `poimen tab list`, and `poimen pane list`.\n\
- Discover built-in patterns (including Shepherd topologies: `orchestrator-worker`, `hierarchical`, `blackboard`, `market`, `agentcoder`, `reflection-loop`, `tdd`, `planner-workers-reviewer`, `self-debug`, `mutation-testing`) with `poimen catalog list pattern` and preview without side effects via `poimen pattern plan @<name> --revision <rev> -- <goal>`.\n\
- Check local slots with `poimen agent coord capacity` and connected mesh machines with `poimen agent coord fleet`.\n\
- Delegate locally with `poimen agent coord delegate --role tester --name checks --task \"Test the patch\"` or remotely with `--machine <PEER_ID_OR_PREFIX> [--memory-mib <MIB>]` only if authorized; track remote work with `poimen agent coord remote-status --assignment-uid <UUID>` and stop it with `poimen agent coord remote-cancel --assignment-uid <UUID>`.\n\
- Use `poimen-control` for terminal/pane inspection and `poimen-events` for partitioned topic streams, consumer groups, and replay.\n\
- Respect `zero_quota` / `quota_memory` / `quota_sessions` refusals (only the target machine's operator can run `poimen mesh quota`).\n\
- Check exit codes strictly: `0` ok JSON stdout, `1` runtime error JSON stderr, `2` usage error.",
        ),
        (
            "poimen-control",
            "Use when running inside a Poimen pane and inspecting or controlling workspaces, tabs, panes, commands, or peer agents via the poimen CLI (Requires POIMEN_ENV=1).",
            "# Poimen Terminal & Pane Control\n\n\
Verify you are running inside a managed Poimen pane before issuing control commands (`test \"${POIMEN_ENV:-}\" = 1`). Never attempt to control another session outside Poimen.\n\n\
## Discover Live State\n\
- Check caller context: `POIMEN_WORKSPACE_ID`, `POIMEN_TAB_ID`, `POIMEN_PANE_ID`, `POIMEN_SOCKET`.\n\
- Inspect live topology: `poimen workspace list`, `poimen tab list`, `poimen pane list`, `poimen agent list`, `poimen agent whoami`.\n\
- Always parse IDs (`w1`, `w1:t1`, `w1:p1`, agent names) from JSON responses instead of guessing.\n\n\
## Inspect & Coordinate Peer Panes Safely\n\
- Read peer output without interrupting them: `poimen agent read <agent|pane> --mode visible --lines 80` or `--mode recent`.\n\
- Wait for settled milestones: `poimen agent wait <agent|pane> --until \"<TEXT>\" --timeout-ms 30000`.\n\
- Prompt an idle peer safely (aborts with `agent_blocked` if an approval/question prompt is open): `poimen agent prompt <agent|pane> \"<instruction>\" [--wait --until \"<marker>\"]`.\n\
- If a wait returns `blocked` or times out, inspect `poimen agent read` before sending anything; do not blindly resubmit.\n\n\
## Safety Rules\n\
- Prefer `--current` or explicit pane/agent IDs; never rely on another client's focused pane.\n\
- Never close workspaces, tabs, panes, or sessions you did not create unless the operator explicitly asked.\n\
- Never stop the running daemon (`poimen daemon`) or kill other agents' terminals from inside an active session.\n\
- Answering a trust, login, or permission dialog in another agent's pane belongs strictly to the human operator: report what the pane shows instead of pressing keys.\n\
- Check exit codes: `0` ok JSON on stdout, `1` runtime error JSON on stderr, `2` CLI usage error.",
        ),
        (
            "poimen-events",
            "Use when collaborating over Poimen's partitioned topic bus, consumer groups, fenced lease acks, and read-only replay.",
            "# Event-Driven Topic Bus in Poimen\n\n\
Poimen provides a durable SQLite-backed partitioned topic bus alongside direct peer messaging.\n\n\
## Core Concepts\n\
1. **Topics & Run Isolation:** Publish domain events to named topics (`orders`, `results`, `board`, `ask`, `bid`, `transaction`). Topics belonging to a pattern run are isolated by `run_uid` so concurrent runs never share messages, offsets, leases, or limits.\n\
2. **Partitions & Ordering:** Pass `--key` / `key` so related items always land on the same partition in strict offset order. Without a key, Poimen distributes across partitions via persistent round-robin.\n\
3. **Consumer Groups & Fenced Leases:** Join a shared group (`poimen_topic_subscribe` / `poimen agent coord topic-subscribe`). Omit `group` on subsequent calls to inherit your existing group on that topic. Each partition lease carries a `lease_generation`; pass it when acknowledging (`poimen_topic_ack`) so stale acks after reassignment are rejected.\n\
4. **Hard Message Caps:** Topics may set `max_messages`. Once reached, `publish` is rejected with an explicit limit error: stop publishing and report what remains unresolved.\n\
5. **Idle Wake Notices:** Publishing notifies idle subscribers holding a lease on that partition; non-MCP agents receive a sanitized excerpt directly in their terminal.\n\n\
## Commands & MCP Tools\n\
- **MCP (preferred inside agents):** `poimen_topic_list`, `poimen_topic_create`, `poimen_topic_publish`, `poimen_topic_subscribe`, `poimen_topic_poll`, `poimen_topic_ack`, `poimen_topic_replay`, `poimen_topic_groups`.\n\
- **Agent CLI (`poimen agent coord`):** `topic-list`, `topic-create`, `topic-publish`, `topic-subscribe`, `topic-poll`, `topic-ack`, `topic-replay`, `topic-groups`.\n\
- **Operator CLI:** `poimen topic list|create|publish|subscribe|tail|replay|groups`.\n\n\
Always acknowledge an offset only after finishing processing, and use `replay` for read-only inspection without advancing any consumer group's offset.",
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
                is_global: name == "poimen-comms",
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

pub(crate) fn check_directory(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(true),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("expected real skills directory {}", path.display()),
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

// Inspect each managed ancestor, stopping at the user-selected configuration
// root or the project root. Do not follow a link at .poimen or skills.
pub(crate) fn check_root(dir: &Path) -> io::Result<bool> {
    if let Some(parent) = dir.parent()
        && matches!(
            parent.file_name().and_then(|n| n.to_str()),
            Some(".poimen" | "poimen" | "skills")
        )
    {
        check_directory(parent)?;
    }
    check_directory(dir)
}

fn overlay_skills_dir(
    dir: &Path,
    tier: SkillTier,
    force_global: bool,
    catalog: &mut BTreeMap<String, SkillDoc>,
) -> Result<(), String> {
    if !check_root(dir).map_err(|e| e.to_string())? {
        return Ok(());
    }
    let entries =
        fs::read_dir(dir).map_err(|e| format!("cannot read skills dir {}: {e}", dir.display()))?;
    for entry in entries {
        let path = entry.map_err(|e| e.to_string())?.path();
        let meta = fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
        if meta.is_symlink() {
            return Err(format!("refusing linked skill {}", path.display()));
        }
        if !meta.is_dir() {
            continue;
        }
        let Some(folder_name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if folder_name == "_global" && !force_global {
            if tier == SkillTier::Project {
                return Err("project skills cannot use _global; review and install global skills under user settings".into());
            }
            overlay_skills_dir(&path, tier, true, catalog)?;
            continue;
        }
        let skill_file = path.join("SKILL.md");
        match fs::symlink_metadata(&skill_file) {
            Ok(m) if m.is_file() => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            _ => {
                return Err(format!(
                    "expected regular skill file {}",
                    skill_file.display()
                ));
            }
        }
        let raw = read_limited(&skill_file, MAX_SKILL_BYTES, None)
            .map_err(|e| format!("cannot read {}: {e}", skill_file.display()))?;
        let (name, description, body) = parse_skill_md(folder_name, &raw, &skill_file)?;
        let mut shadowed = Vec::new();
        let mut was_global = force_global;
        if let Some(prev) = catalog.get(&name) {
            if tier == SkillTier::Project && prev.is_global {
                return Err(format!(
                    "project skill {name:?} cannot replace a global skill"
                ));
            }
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
    for name in &skills_cfg.global {
        if let Some(skill) = catalog.get_mut(name) {
            skill.is_global = true;
        }
    }
    if let Some(pd) = project_dir {
        overlay_skills_dir(pd, SkillTier::Project, false, &mut catalog)?;
    }
    let disabled_set: BTreeSet<&str> = skills_cfg.disabled.iter().map(String::as_str).collect();
    for (name, doc) in &mut catalog {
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
    explain_skills(role, catalog, skills_cfg, repo_dir)
        .into_iter()
        .map(|(doc, _)| doc)
        .collect()
}

/// Preserve selection order and every matching rule. Disabled definitions always lose.
pub fn explain_skills(
    role: &RoleSpec,
    catalog: &BTreeMap<String, SkillDoc>,
    skills_cfg: &SkillsConfig,
    repo_dir: Option<&Path>,
) -> Vec<(SkillDoc, Vec<&'static str>)> {
    let mut selected: Vec<(SkillDoc, Vec<&'static str>)> = Vec::new();
    let mut positions = BTreeMap::<String, usize>::new();
    let mut add = |name: &str, reason| {
        if let Some(doc) = catalog.get(name).filter(|d| !d.is_disabled) {
            let index = *positions.entry(name.to_string()).or_insert_with(|| {
                selected.push((doc.clone(), Vec::new()));
                selected.len() - 1
            });
            if !selected[index].1.contains(&reason) {
                selected[index].1.push(reason);
            }
        }
    };
    for doc in catalog.values().filter(|d| d.is_global) {
        add(&doc.name, "global");
    }
    for name in &role.skills {
        add(name, "role");
    }
    if skills_cfg.auto_detect_language
        && writes_code(role)
        && let Some(dir) = repo_dir
    {
        for name in detect_repo_language_skills(dir) {
            add(name, "language");
        }
    }
    selected
}

/// Language skills only help roles that write, test, review or debug code.
fn writes_code(role: &RoleSpec) -> bool {
    role.skills.iter().any(|name| {
        matches!(
            name.as_str(),
            "implement-task" | "write-tests" | "code-review" | "debug"
        ) || name.starts_with("lang-")
    })
}

/// Create `<base_skills_dir>/<name>/SKILL.md` with private `0700`/`0600` permissions.
pub fn create_skill_file(
    base_skills_dir: &Path,
    name: &str,
    description: &str,
    body: Option<&str>,
) -> io::Result<PathBuf> {
    validate_slug(name).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    if name == "_global" || description.contains(['\n', '\r']) {
        return Err(io::Error::other(
            "reserved skill name or multiline description",
        ));
    }
    let desc = if description.trim().is_empty() {
        format!("Use when applying {name} conventions.")
    } else {
        description.trim().to_string()
    };
    let skill_dir = base_skills_dir.join(name);
    check_root(base_skills_dir)?;
    check_directory(&skill_dir)?;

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
    let rendered = doc.to_markdown();
    if rendered.len() as u64 > MAX_SKILL_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "skill exceeds 64 KiB",
        ));
    }
    parse_skill_md(name, &rendered, &skill_path).map_err(io::Error::other)?;
    write_private(&skill_path, rendered.as_bytes(), false)?;
    Ok(skill_path)
}

/// Validate YAML front matter and save `<base_skills_dir>/<name>/SKILL.md` (`0700`/`0600`).
pub fn save_skill_markdown(
    base_skills_dir: &Path,
    name: &str,
    raw_markdown: &str,
    overwrite: bool,
) -> io::Result<PathBuf> {
    validate_slug(name).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    if name == "_global" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "reserved skill name '_global'",
        ));
    }
    if raw_markdown.len() as u64 > MAX_SKILL_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "skill exceeds 64 KiB",
        ));
    }
    let skill_dir = base_skills_dir.join(name);
    check_root(base_skills_dir)?;
    check_directory(&skill_dir)?;
    let skill_path = skill_dir.join("SKILL.md");
    parse_skill_md(name, raw_markdown, &skill_path)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    write_private(&skill_path, raw_markdown.as_bytes(), overwrite)?;
    Ok(skill_path)
}

/// Remove a user/project skill folder on disk (restoring a built-in if one exists).
pub fn reset_or_delete_skill_dir(skills_dir: &Path, name: &str) -> io::Result<bool> {
    validate_slug(name).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    check_root(skills_dir)?;
    check_directory(&skills_dir.join("_global"))?;
    let mut removed = false;
    for candidate in [skills_dir.join(name), skills_dir.join("_global").join(name)] {
        if check_directory(&candidate)? {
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
    check_root(bundle_dir)?;
    private_directory(bundle_dir)?;
    let mut index = String::from("# Active Poimen Skills\n\n");
    for sk in skills {
        validate_slug(&sk.name).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let file = bundle_dir.join(&sk.name).join("SKILL.md");
        write_private(&file, sk.to_markdown().as_bytes(), true)?;
        index.push_str(&format!(
            "- **{}** ({}): {}\n",
            sk.name,
            sk.tier.as_str(),
            sk.description
        ));
    }

    let index_path = bundle_dir.join("INDEX.md");
    write_private(&index_path, index.as_bytes(), true)?;
    Ok(bundle_dir.to_path_buf())
}
