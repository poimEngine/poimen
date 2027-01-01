//! Scriptable JSON CLI for `poimen vendor`, `poimen role`, `poimen skill` (#120) and `poimen spawn` (#121).

use crate::json_cli::{
    CliError, connect_daemon, daemon_err, holder_write, list_agents, list_sessions,
};
use poimen_config::roles::upsert_project_roles;
use poimen_config::{
    Config, PermissionCeiling, RoleResourceTier, RoleSpec, SkillDoc, config_root,
    create_skill_file, delete_role_in_toml, effective_skills_for_role, export_role_toml,
    load as load_config, load_skill_catalog, mutate_role_skill_in_toml, mutate_skills_list_in_toml,
    probe_machine_presence, project_skills_dir, render_pattern_ascii_tree,
    reset_or_delete_skill_dir, resolve_vendor_for_role, upsert_role_in_toml, user_file,
    user_skills_dir, validate_roles_and_vendors, validate_slug,
};
use poimen_daemon::adapters::maybe_create_git_worktree;
use poimen_daemon::{current_uid, read_meta, session_dir};
use poimen_domain::topology::WorkspaceId;
use poimen_protocol::{MessageKindInfo, RequestBody, ResponseBody, coordination::EventRunAction};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

fn usage(msg: impl Into<String>) -> CliError {
    CliError::Usage {
        json: true,
        message: msg.into(),
    }
}

fn runtime_err(code: impl Into<String>, msg: impl Into<String>) -> CliError {
    CliError::JsonRuntime {
        code: code.into(),
        message: msg.into(),
    }
}

/// A launch that failed after creating a worktree must not leave it behind. Git keeps any
/// worktree or branch that holds work, and the error then says what was kept.
fn abandon(path: &Option<PathBuf>, branch: &Option<String>, error: CliError) -> CliError {
    let (Some(path), Some(branch)) = (path, branch) else {
        return error;
    };
    match (
        poimen_daemon::adapters::discard_unused_worktree(path, branch),
        error,
    ) {
        (Err(kept), CliError::JsonRuntime { code, message }) => CliError::JsonRuntime {
            code,
            message: format!("{message}; {kept}"),
        },
        (_, error) => error,
    }
}

fn print_json(v: &Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(v).unwrap_or_else(|_| v.to_string())
    );
}

struct LoadedEnv {
    config_root: PathBuf,
    cwd: PathBuf,
    config: Config,
    catalog: BTreeMap<String, SkillDoc>,
}

fn load_env() -> Result<LoadedEnv, CliError> {
    load_env_at(None)
}

fn load_env_at(cwd_override: Option<&Path>) -> Result<LoadedEnv, CliError> {
    let root = config_root(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
    .map_err(|e| runtime_err("config_root_error", e.to_string()))?;
    let euid = current_uid().map_err(|e| runtime_err("uid_error", e.to_string()))?;
    let cwd = match cwd_override {
        Some(dir) => dir
            .canonicalize()
            .map_err(|e| runtime_err("invalid_cwd", e.to_string()))?,
        None => std::env::current_dir().map_err(|e| runtime_err("invalid_cwd", e.to_string()))?,
    };
    let project_cfg = cwd.join(".poimen").join("config.toml");
    let project_opt = project_cfg.exists().then_some(project_cfg.as_path());
    let resolved = load_config(&root, project_opt, euid)
        .map_err(|e| runtime_err("config_error", e.to_string()))?;

    let u_skills = user_skills_dir(&root);
    let p_skills = project_skills_dir(&cwd);
    let catalog = load_skill_catalog(
        Some(&u_skills),
        Some(p_skills.as_path()),
        &resolved.config.skills,
    )
    .map_err(|e| runtime_err("skills_error", e))?;

    Ok(LoadedEnv {
        config_root: root,
        cwd,
        config: resolved.config,
        catalog,
    })
}

pub fn validate_all_roles_and_skills() -> Result<(), String> {
    let env = load_env().map_err(|e| match e {
        CliError::Message(m)
        | CliError::JsonRuntime { message: m, .. }
        | CliError::Usage { message: m, .. } => m,
    })?;
    let known: BTreeSet<String> = env.catalog.keys().cloned().collect();
    validate_roles_and_vendors(&env.config.roles, &env.config.vendors, &known)
}

pub fn run_vendor(args: &[String]) -> Result<(), CliError> {
    let sub = args.first().map(String::as_str).unwrap_or("");
    if sub != "list" {
        return Err(usage("usage: poimen vendor list"));
    }
    let env = load_env()?;
    let vendors: Vec<Value> = env
        .config
        .vendors
        .values()
        .map(|v| {
            let available = v.available();
            json!({
                "name": v.name,
                "command": v.command,
                "default_model": v.default_model,
                "skills_mode": v.skills_mode.as_str(),
                "acp_mode": v.acp_mode,
                "acp_modes": v.acp_modes.iter()
                    .map(|(level, mode)| (level.as_str(), mode))
                    .collect::<BTreeMap<_, _>>(),
                "disabled": v.disabled,
                "available": available,
                "adapter": v.adapter(),
                "capabilities": v.adapter().capabilities(),
                "builtin": v.builtin,
            })
        })
        .collect();
    print_json(&json!({ "ok": true, "vendors": vendors }));
    Ok(())
}

pub fn run_machine(args: &[String]) -> Result<(), CliError> {
    let sub = args.first().map(String::as_str).unwrap_or("");
    if sub != "list" {
        return Err(usage("usage: poimen machine list"));
    }
    let env = load_env()?;
    let mut machines = vec![json!({
        "name": "local",
        "address": "127.0.0.1",
        "role": "hub",
        "presence": "[online]",
        "local": true,
    })];
    for m in env.config.machines.values() {
        let presence = probe_machine_presence(m, 120);
        machines.push(json!({
            "name": m.name,
            "address": m.address,
            "port": m.port,
            "role": m.role.as_str(),
            "user": m.user,
            "wireguard_iface": m.wireguard_iface,
            "presence": presence.badge(),
            "local": false,
        }));
    }
    print_json(&json!({ "ok": true, "machines": machines }));
    Ok(())
}

pub fn plan_pattern(args: &[String]) -> Result<(), CliError> {
    const USAGE: &str = "usage: poimen pattern plan FILE --revision REV -- GOAL...";
    let [path, flag, revision, end, words @ ..] = args else {
        return Err(usage(USAGE));
    };
    let goal = words.join(" ");
    if flag != "--revision" || end != "--" || revision.trim().is_empty() || goal.trim().is_empty() {
        return Err(usage(USAGE));
    }
    let flow =
        poimen_config::catalog::load_reference(path).map_err(|e| runtime_err("invalid_flow", e))?;
    let config = load_env()?.config;
    if flow.version == poimen_domain::flow::VERSION_V3 {
        poimen_domain::bus::validate_request_id(revision)
            .map_err(|_| runtime_err("invalid_pattern", "invalid input revision"))?;
        let compiled = poimen_config::patterns::compile_relationship_plan(&flow, &config)
            .map_err(|e| runtime_err("invalid_pattern", e))?;
        print_json(
            &json!({"ok":true,"preview":true,"version":flow.version,"input_revision":revision,"goal":goal,"ready":[flow.coordinator],"compiled":compiled}),
        );
        return Ok(());
    }
    let starters: Option<Vec<String>> = flow.is_event_driven().then(|| {
        flow.nodes
            .iter()
            .filter(|n| n.start)
            .map(|n| n.id.clone())
            .collect()
    });
    let compiled = poimen_daemon::controllers::patterns::CompiledPattern::compile(
        flow, &config, revision, &goal,
    )
    .map_err(|e| runtime_err("invalid_pattern", e))?;
    let ready: Vec<&str> = match &starters {
        Some(ids) => ids.iter().map(String::as_str).collect(),
        None => {
            let blocked: BTreeSet<_> = compiled
                .plan()
                .dependencies
                .iter()
                .map(|d| d.node_uid)
                .collect();
            compiled
                .plan()
                .nodes
                .iter()
                .filter(|n| !blocked.contains(&n.uid))
                .map(|n| n.name.as_str())
                .collect()
        }
    };
    print_json(&json!({"ok":true,"preview":true,"ready":ready,"compiled":compiled}));
    Ok(())
}

pub fn run_pattern(runtime_dir: &Path, args: &[String]) -> Result<(), CliError> {
    let Some(sub) = args.first().map(String::as_str) else {
        return Err(usage(
            "usage: poimen pattern <list|show|new|duplicate|validate|delete|plan|run> ...",
        ));
    };
    let env = load_env()?;
    match sub {
        "list" => run_pattern_list(&env),
        "show" => run_pattern_show(&env, &args[1..]),
        "new" => run_pattern_new(runtime_dir, &env, &args[1..]),
        "duplicate" => run_pattern_duplicate(runtime_dir, &env, &args[1..]),
        "validate" => run_pattern_validate(&env, &args[1..]),
        "delete" => run_pattern_delete(runtime_dir, &env, &args[1..]),
        "observe" | "evidence" => inspect_run_member(runtime_dir, sub, &args[1..]),
        "runs" | "pause" | "resume" | "status" | "stop" => {
            event_control(runtime_dir, sub, &args[1..])
        }
        "run" => run_pattern_launch(runtime_dir, &env, &args[1..]),
        other => Err(usage(format!("unknown pattern subcommand {other:?}"))),
    }
}

fn render_flow_ascii(name: &str, flow: &poimen_domain::flow::Flow) -> Vec<String> {
    let mut lines = vec![format!(
        "Pattern @{name} (v{} {} · coordinator: {})",
        flow.version,
        flow.effective_kind().as_str(),
        flow.coordinator
    )];
    if !flow.topics.is_empty() {
        lines.push("  Topics:".into());
        for t in &flow.topics {
            let cap = t
                .max_messages
                .map(|m| format!(" max={m}"))
                .unwrap_or_default();
            lines.push(format!("    [{}] partitions={}{cap}", t.name, t.partitions));
        }
    }
    lines.push("  Nodes:".into());
    for n in &flow.nodes {
        let mut flags = Vec::new();
        if n.start {
            flags.push("start".to_string());
        }
        if n.effective_replicas() > 1 {
            flags.push(format!(
                "x{} @{}",
                n.effective_replicas(),
                n.effective_consumer_group()
            ));
        }
        if let Some(v) = &n.vendor {
            flags.push(format!("vendor={v}"));
        }
        if let Some(m) = &n.model {
            flags.push(format!("model={m}"));
        }
        let meta = if flags.is_empty() {
            String::new()
        } else {
            format!(" [{}]", flags.join(" "))
        };
        let mut io = Vec::new();
        if !n.consumes.is_empty() {
            io.push(format!("in:{}", n.consumes.join(",")));
        }
        if !n.publishes.is_empty() {
            io.push(format!("out:{}", n.publishes.join(",")));
        }
        let io_str = if io.is_empty() {
            String::new()
        } else {
            format!(" ({})", io.join(" | "))
        };
        lines.push(format!("    {} ({}){meta}{io_str}", n.id, n.role));
    }
    if !flow.edges.is_empty() {
        lines.push("  Edges:".into());
        for e in &flow.edges {
            lines.push(format!("    {} -> {}.{}", e.from, e.to, e.input));
        }
    }
    lines
}

fn run_pattern_list(env: &LoadedEnv) -> Result<(), CliError> {
    let ordered: Vec<Value> = env
        .config
        .patterns
        .values()
        .map(|p| {
            json!({
                "name": p.name,
                "description": p.description,
                "roles": p.steps.iter().map(|s| s.role.as_str()).collect::<Vec<_>>(),
                "builtin": p.builtin,
            })
        })
        .collect();
    let resolved = poimen_config::patterns::resolve_all_patterns(&env.config_root, &env.cwd)
        .map_err(|e| runtime_err("pattern_catalog_error", e))?;
    let flows: Vec<Value> = resolved
        .into_iter()
        .map(|r| {
            json!({
                "name": r.name,
                "reference": format!("@{}", r.name),
                "tier": r.tier.as_str(),
                "layers": r.layers.iter().map(|t| t.as_str()).collect::<Vec<_>>(),
                "path": r.path.map(|p| p.display().to_string()),
                "version": r.flow.version,
                "kind": r.flow.effective_kind().as_str(),
                "coordinator": r.flow.coordinator,
                "description": r.flow.description,
                "summary": r.flow.summary,
                "when_to_use": r.flow.when_to_use,
                "example": r.flow.example,
                "nodes_count": r.flow.nodes.len(),
                "topics_count": r.flow.topics.len(),
                "builtin": r.tier == poimen_config::patterns::PatternTier::Builtin,
            })
        })
        .collect();
    print_json(&json!({ "ok": true, "patterns": ordered, "flows": flows }));
    Ok(())
}

fn run_pattern_show(env: &LoadedEnv, args: &[String]) -> Result<(), CliError> {
    let name = args
        .first()
        .ok_or_else(|| usage("usage: poimen pattern show <NAME|@NAME|FILE>"))?;

    // Preserve classic ordered patterns when queried by bare name unless overridden by a typed flow.
    if !name.starts_with('@')
        && !name.contains('/')
        && !name.ends_with(".toml")
        && !name.ends_with(".json")
        && let Some(p) = env.config.patterns.get(name)
        && poimen_config::patterns::resolve_pattern(&env.config_root, &env.cwd, name).is_err()
    {
        print_json(&json!({
            "ok": true,
            "pattern": {
                "name": p.name,
                "description": p.description,
                "builtin": p.builtin,
                "steps": p.steps.iter().map(|s| json!({
                    "role": s.role,
                    "task_hint": s.task_hint,
                })).collect::<Vec<_>>(),
                "ascii_tree": render_pattern_ascii_tree(p),
            }
        }));
        return Ok(());
    }

    let resolved = poimen_config::patterns::resolve_pattern(&env.config_root, &env.cwd, name)
        .map_err(|e| runtime_err("unknown_pattern", e))?;
    let diagnostics =
        poimen_config::patterns::validate_flow_with_config(&resolved.flow, &env.config);
    let ascii = render_flow_ascii(&resolved.name, &resolved.flow);
    print_json(&json!({
        "ok": true,
        "pattern": {
            "name": resolved.name,
            "reference": format!("@{}", resolved.name),
            "tier": resolved.tier.as_str(),
            "layers": resolved.layers.iter().map(|t| t.as_str()).collect::<Vec<_>>(),
            "path": resolved.path.map(|p| p.display().to_string()),
            "version": resolved.flow.version,
            "kind": resolved.flow.effective_kind().as_str(),
            "flow": resolved.flow,
            "diagnostics": diagnostics,
            "ascii_tree": ascii,
        }
    }));
    Ok(())
}

fn require_explicit_scope(
    project: bool,
    user: bool,
    cmd_usage: &str,
) -> Result<poimen_config::patterns::PatternScope, CliError> {
    match (project, user) {
        (true, false) => Ok(poimen_config::patterns::PatternScope::Project),
        (false, true) => Ok(poimen_config::patterns::PatternScope::User),
        (true, true) => Err(usage("specify only one of --project or --user")),
        (false, false) => Err(usage(format!(
            "explicit scope required (--project or --user): {cmd_usage}"
        ))),
    }
}

fn save_cli_pattern(
    runtime: &Path,
    env: &LoadedEnv,
    scope: poimen_config::patterns::PatternScope,
    name: &str,
    flow: &poimen_domain::flow::Flow,
    force: bool,
) -> Result<PathBuf, CliError> {
    if let Some(mut writer) = crate::library::PatternWriter::connect(runtime, &env.cwd, scope)? {
        let source = poimen_config::patterns::preview_toml(flow)
            .map_err(|e| runtime_err("invalid_pattern", e))?;
        writer.save(name, &source, force)?;
        return Ok(scope
            .dir(&env.config_root, &env.cwd)
            .join(format!("{name}.toml")));
    }
    poimen_config::patterns::save_pattern(&env.config_root, &env.cwd, scope, name, flow, force)
        .map_err(|e| runtime_err("pattern_save_failed", e))
}

fn run_pattern_new(runtime: &Path, env: &LoadedEnv, args: &[String]) -> Result<(), CliError> {
    const CMD_USAGE: &str = "usage: poimen pattern new <NAME> (--project | --user) [--kind <dag|orchestrator-worker|hierarchical|blackboard|market>] [--from <REF>] [--description <TEXT>] [--force]";
    let Some(name) = args.first().filter(|a| !a.starts_with('-')) else {
        return Err(usage(CMD_USAGE));
    };
    validate_slug(name).map_err(usage)?;

    let mut project = false;
    let mut user = false;
    let mut force = false;
    let mut kind = poimen_domain::flow::FlowKind::OrchestratorWorker;
    let mut kind_set = false;
    let mut from_ref: Option<String> = None;
    let mut description: Option<String> = None;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--project" => {
                project = true;
                i += 1;
            }
            "--user" => {
                user = true;
                i += 1;
            }
            "--force" => {
                force = true;
                i += 1;
            }
            "--kind" => {
                let raw = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--kind requires a value"))?;
                kind = poimen_domain::flow::FlowKind::parse_str(raw).ok_or_else(|| {
                    usage(format!(
                        "invalid --kind {raw:?}; expected dag|orchestrator-worker|hierarchical|blackboard|market"
                    ))
                })?;
                kind_set = true;
                i += 2;
            }
            "--from" => {
                let raw = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--from requires a pattern name or file"))?;
                from_ref = Some(raw.clone());
                i += 2;
            }
            "--description" => {
                let raw = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--description requires text"))?;
                description = Some(raw.clone());
                i += 2;
            }
            other => return Err(usage(format!("unknown option {other:?}; {CMD_USAGE}"))),
        }
    }

    let scope = require_explicit_scope(project, user, CMD_USAGE)?;
    let flow = if let Some(source) = from_ref.as_deref() {
        let mut f = poimen_config::patterns::resolve_pattern(&env.config_root, &env.cwd, source)
            .map_err(|e| runtime_err("unknown_pattern", e))?
            .flow;
        if kind_set {
            f.version = poimen_domain::flow::VERSION_V2;
            f.kind = Some(kind);
        }
        if let Some(desc) = description {
            f.description = Some(desc);
        }
        f
    } else {
        poimen_config::patterns::starter_flow_for_kind(kind, description)
    };

    if let Some(err) = poimen_config::patterns::validate_flow_with_config(&flow, &env.config)
        .into_iter()
        .find(poimen_domain::flow::Diagnostic::is_error)
    {
        return Err(runtime_err("invalid_pattern", err.message));
    }
    let path = save_cli_pattern(runtime, env, scope, name, &flow, force)?;
    // Ensure deterministic output metadata.
    flow.validate()
        .map_err(|e| runtime_err("invalid_pattern", e))?;
    print_json(&json!({
        "ok": true,
        "name": name,
        "reference": format!("@{name}"),
        "scope": scope.as_str(),
        "path": path.display().to_string(),
        "version": flow.version,
        "kind": flow.effective_kind().as_str(),
    }));
    Ok(())
}

fn run_pattern_duplicate(runtime: &Path, env: &LoadedEnv, args: &[String]) -> Result<(), CliError> {
    const CMD_USAGE: &str =
        "usage: poimen pattern duplicate <SOURCE> <NEW_NAME> (--project | --user) [--force]";
    if args.len() < 2 || args[0].starts_with('-') || args[1].starts_with('-') {
        return Err(usage(CMD_USAGE));
    }
    let source = &args[0];
    let target = &args[1];
    validate_slug(target).map_err(usage)?;

    let mut project = false;
    let mut user = false;
    let mut force = false;
    for flag in &args[2..] {
        match flag.as_str() {
            "--project" => project = true,
            "--user" => user = true,
            "--force" => force = true,
            other => return Err(usage(format!("unknown option {other:?}; {CMD_USAGE}"))),
        }
    }
    let scope = require_explicit_scope(project, user, CMD_USAGE)?;
    let resolved = poimen_config::patterns::resolve_pattern(&env.config_root, &env.cwd, source)
        .map_err(|e| runtime_err("unknown_pattern", e))?;
    let path = save_cli_pattern(runtime, env, scope, target, &resolved.flow, force)?;
    print_json(&json!({
        "ok": true,
        "source": resolved.name,
        "source_tier": resolved.tier.as_str(),
        "name": target,
        "reference": format!("@{target}"),
        "scope": scope.as_str(),
        "path": path.display().to_string(),
        "version": resolved.flow.version,
        "kind": resolved.flow.effective_kind().as_str(),
    }));
    Ok(())
}

fn run_pattern_validate(env: &LoadedEnv, args: &[String]) -> Result<(), CliError> {
    const CMD_USAGE: &str = "usage: poimen pattern validate <NAME|@NAME|FILE> [--strict]";
    let Some(reference) = args.first().filter(|a| !a.starts_with('-')) else {
        return Err(usage(CMD_USAGE));
    };
    let mut strict = false;
    for flag in &args[1..] {
        match flag.as_str() {
            "--strict" => strict = true,
            other => return Err(usage(format!("unknown option {other:?}; {CMD_USAGE}"))),
        }
    }
    let (meta, flow) =
        poimen_config::patterns::resolve_pattern_unchecked(&env.config_root, &env.cwd, reference)
            .map_err(|e| runtime_err("invalid_flow", e))?;
    let mut diagnostics = poimen_config::patterns::validate_flow_with_config(&flow, &env.config);
    diagnostics.extend(poimen_config::bindings::skill_diagnostics(
        &flow,
        &env.config,
        &env.catalog,
    ));
    let error_count = diagnostics.iter().filter(|d| d.is_error()).count();
    let warning_count = diagnostics.len() - error_count;
    let valid = error_count == 0 && (!strict || warning_count == 0);
    print_json(&json!({
        "ok": valid,
        "valid": valid,
        "name": meta.name,
        "tier": meta.tier.map(|t| t.as_str()),
        "layers": meta.layers.iter().map(|t| t.as_str()).collect::<Vec<_>>(),
        "path": meta.path.map(|p| p.display().to_string()),
        "version": flow.version,
        "kind": flow.effective_kind().as_str(),
        "error_count": error_count,
        "warning_count": warning_count,
        "diagnostics": diagnostics,
    }));
    if valid {
        Ok(())
    } else {
        Err(runtime_err(
            "invalid_pattern",
            format!(
                "pattern '{}' failed validation with {error_count} error(s) and {warning_count} warning(s)",
                meta.name
            ),
        ))
    }
}

fn run_pattern_delete(runtime: &Path, env: &LoadedEnv, args: &[String]) -> Result<(), CliError> {
    const CMD_USAGE: &str = "usage: poimen pattern delete <NAME> (--project | --user)";
    let Some(name) = args.first().filter(|a| !a.starts_with('-')) else {
        return Err(usage(CMD_USAGE));
    };
    let clean_name = name.strip_prefix('@').unwrap_or(name);
    validate_slug(clean_name).map_err(usage)?;
    let mut project = false;
    let mut user = false;
    for flag in &args[1..] {
        match flag.as_str() {
            "--project" => project = true,
            "--user" => user = true,
            other => return Err(usage(format!("unknown option {other:?}; {CMD_USAGE}"))),
        }
    }
    let scope = require_explicit_scope(project, user, CMD_USAGE)?;
    let path = if let Some(mut writer) =
        crate::library::PatternWriter::connect(runtime, &env.cwd, scope)?
    {
        let format = writer.delete(clean_name)?;
        scope
            .dir(&env.config_root, &env.cwd)
            .join(format!("{clean_name}.{}", format.extension()))
    } else {
        poimen_config::patterns::delete_pattern(&env.config_root, &env.cwd, scope, clean_name)
            .map_err(|e| runtime_err("pattern_delete_failed", e))?
    };
    print_json(&json!({
        "ok": true,
        "deleted": clean_name,
        "scope": scope.as_str(),
        "path": path.display().to_string(),
    }));
    Ok(())
}

fn inspect_run_member(runtime: &Path, op: &str, args: &[String]) -> Result<(), CliError> {
    let (run, rest) = args.split_first().ok_or_else(|| usage("missing run UID"))?;
    let mut client = connect_daemon(runtime)?;
    let (args, selected) = match rest {
        [args @ .., flag, value] if flag == "--workspace" => (
            args,
            Some(value.parse().map_err(|_| usage("invalid workspace"))?),
        ),
        _ => (rest, None),
    };
    let workspace = crate::topic::resolve_workspace(&mut client, selected)?;
    let run_uid = run.clone();
    let action = match (op, args) {
        ("observe", []) => EventRunAction::Observe {
            workspace,
            run_uid,
            after: 0,
        },
        ("observe", [flag, value]) if flag == "--after" => EventRunAction::Observe {
            workspace,
            run_uid,
            after: value.parse().map_err(|_| usage("invalid cursor"))?,
        },
        ("evidence", [agent_name]) => EventRunAction::Evidence {
            workspace,
            run_uid,
            agent_name: agent_name.clone(),
        },
        _ => {
            return Err(usage(
                "poimen pattern observe RUN [--after CURSOR] [--workspace W] | evidence RUN MEMBER [--workspace W]",
            ));
        }
    };
    send_event(&mut client, action)
}

fn event_control(runtime: &Path, op: &str, args: &[String]) -> Result<(), CliError> {
    let mut client = connect_daemon(runtime)?;
    let (uid, ws) = match args {
        [] if op == "runs" => (None, None),
        [flag, w] if op == "runs" && flag == "--workspace" => (None, Some(w)),
        [id] => (Some(id), None),
        [w, id] => (Some(id), Some(w)),
        [id, flag, w] if flag == "--workspace" => (Some(id), Some(w)),
        _ => {
            return Err(usage(
                "poimen pattern runs | status|pause|resume|stop RUN [--workspace W]",
            ));
        }
    };
    let ws = ws
        .map(|s| s.parse().map_err(|_| usage("invalid workspace")))
        .transpose()?;
    let action = if op == "runs" && uid.is_none() {
        EventRunAction::List { workspace: ws }
    } else {
        let workspace = crate::topic::resolve_workspace(&mut client, ws)?;
        let run_uid = uid.ok_or_else(|| usage("missing run uid"))?.to_owned();
        match op {
            "pause" => EventRunAction::Pause { workspace, run_uid },
            "resume" => EventRunAction::Resume { workspace, run_uid },
            "stop" => EventRunAction::Stop { workspace, run_uid },
            "status" => EventRunAction::Status { workspace, run_uid },
            _ => return Err(usage("poimen pattern runs [--workspace W]")),
        }
    };
    send_event(&mut client, action)
}

fn send_event(
    client: &mut crate::client::DaemonClient,
    action: EventRunAction,
) -> Result<(), CliError> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    let reply = client
        .0
        .call_until(RequestBody::EventRun { action }, deadline)
        .map_err(|e| runtime_err("event_run", e.to_string()))?;
    match reply {
        ResponseBody::EventRun { data } => {
            print_json(&data);
            Ok(())
        }
        ResponseBody::Error { code, message } => {
            Err(runtime_err(format!("{code:?}").to_lowercase(), message))
        }
        _ => Err(runtime_err("event_run", "unexpected daemon response")),
    }
}

fn run_pattern_launch(
    runtime_dir: &Path,
    env: &LoadedEnv,
    args: &[String],
) -> Result<(), CliError> {
    let Some(name) = args.first().filter(|a| !a.starts_with('-')) else {
        return Err(usage(
            "usage: poimen pattern run <NAME> [TASK...] [--confirm [--review DIGEST]] [--workspace <W>] [--cwd <DIR>] [--no-worktree] [--shell-fallback] [--command <CMD>] [--no-prompt-paste]",
        ));
    };
    let mut workspace_override: Option<WorkspaceId> = None;
    let mut cwd_override: Option<PathBuf> = None;
    let mut no_worktree = false;
    let mut shell_fallback = false;
    let mut command_override: Option<String> = None;
    let mut no_prompt_paste = false;
    let mut task_parts: Vec<String> = Vec::new();

    let mut confirm = false;
    let mut preview = false;
    let mut reviewed = None;
    let mut source_revision = None;
    let mut request_id = None;
    let mut task_uid = None;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--" => {
                task_parts.extend_from_slice(&args[i + 1..]);
                break;
            }
            "--review" | "--request-id" | "--source-revision" => {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| usage("missing review digest or UUID"))?;
                match args[i].as_str() {
                    "--review" => reviewed = Some(value.clone()),
                    "--request-id" => {
                        request_id = Some(crate::pattern_control::request(&args[i..i + 2])?)
                    }
                    _ => {
                        source_revision = Some(
                            value
                                .parse()
                                .map_err(|_| usage("invalid source revision"))?,
                        )
                    }
                }
                i += 2;
            }
            "--preview" => {
                preview = true;
                i += 1;
            }
            "--confirm" | "--yes" => {
                confirm = true;
                i += 1;
            }
            "--task" | "--task-id" => {
                task_uid = Some(
                    args.get(i + 1)
                        .ok_or_else(|| usage("missing task id"))?
                        .clone(),
                );
                i += 2;
            }
            "--workspace" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--workspace requires a workspace id"))?;
                workspace_override = Some(
                    v.parse()
                        .map_err(|e| usage(format!("invalid --workspace {v:?}: {e}")))?,
                );
                i += 2;
            }
            "--cwd" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--cwd requires a directory path"))?;
                cwd_override = Some(PathBuf::from(v));
                i += 2;
            }
            "--no-worktree" => {
                no_worktree = true;
                i += 1;
            }
            "--shell-fallback" => {
                shell_fallback = true;
                i += 1;
            }
            "--command" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--command requires an executable path or name"))?;
                command_override = Some(v.clone());
                i += 2;
            }
            "--no-prompt-paste" => {
                no_prompt_paste = true;
                i += 1;
            }
            other if other.starts_with('-') => {
                return Err(usage(format!("unknown pattern run option {other:?}")));
            }
            other => {
                task_parts.push(other.to_string());
                i += 1;
            }
        }
    }

    let target_env = cwd_override
        .as_deref()
        .map(|dir| load_env_at(Some(dir)))
        .transpose()?;
    let env = target_env.as_ref().unwrap_or(env);
    let resolved = poimen_config::patterns::resolve_for_launch(&env.config_root, &env.cwd, name)
        .map_err(|e| runtime_err("invalid_pattern", e))?;
    if let Some(ref pattern) = resolved {
        pattern
            .flow
            .require_supported_version(poimen_domain::flow::VERSION_V3)
            .map_err(|e| runtime_err("unsupported_flow_version", e))?;
        if pattern.flow.version == poimen_domain::flow::VERSION_V3 && !env.config.flow.demand_driven
        {
            return Err(runtime_err(
                "scheduler_disabled",
                "enable flow.demand_driven before launching a relationship graph",
            ));
        }
    }
    if let Some(ref pattern) = resolved {
        if shell_fallback || no_prompt_paste || pattern.layers.is_empty() {
            return Err(usage("stored flows require a saved name and role delivery"));
        }
        let event = pattern.flow.is_event_driven()
            || pattern.flow.version == poimen_domain::flow::VERSION_V3;
        let mut daemon = connect_daemon(runtime_dir)?;
        let workspace = crate::topic::resolve_workspace(&mut daemon, workspace_override)?;
        let goal = task_parts.join(" ");
        if event && !pattern.flow.requires_bindings() && !preview && !confirm && reviewed.is_none()
        {
            // The existing preview reports live quota and admission constraints.
            return send_event(
                &mut daemon,
                EventRunAction::Start {
                    workspace,
                    pattern_name: pattern.name.clone(),
                    flow_json: serde_json::to_string(&pattern.flow)
                        .map_err(|e| usage(e.to_string()))?,
                    cwd: env.cwd.display().to_string(),
                    goal,
                    confirm: false,
                    reviewed_binding: None,
                    no_worktree,
                    command_override,
                    task_uid,
                },
            );
        }
        let brief = serde_json::to_string(&(&task_uid, &goal)).map_err(|e| usage(e.to_string()))?;
        let (plan, mut client) = crate::pattern_control::StoredRun {
            workspace: workspace.to_string(),
            cwd: env.cwd.display().to_string(),
            input_revision: poimen_daemon::controllers::patterns::result_hash(&brief),
            revision: source_revision,
            request_id: request_id.unwrap_or_else(uuid::Uuid::now_v7),
            options: poimen_sdk::library::LaunchOptions {
                no_worktree,
                command_override,
            },
            task_uid,
            goal,
        }
        .plan(runtime_dir, pattern)?;
        if preview || (!confirm && reviewed.is_none()) {
            return crate::pattern_control::print_review(&plan, &mut client);
        }
        if pattern.flow.requires_bindings() && (!confirm || reviewed.is_none()) {
            return Err(usage(
                "Review the current plan without --confirm, then pass --confirm --review DIGEST",
            ));
        }
        let (uid, resource_version, generation) = plan
            .start(
                &mut client,
                reviewed,
                std::time::Instant::now() + Duration::from_secs(90),
            )
            .map_err(|e| match &e {
                poimen_sdk::ControlError::Rejected { code, .. } if code == "binding_review_required" => usage("Review the current plan without --confirm, then pass --confirm --review DIGEST"),
                _ => crate::json_cli::control_error(e),
            })?;
        if event {
            return send_event(
                &mut daemon,
                EventRunAction::Status {
                    workspace,
                    run_uid: uid.to_string(),
                },
            );
        }
        print_json(
            &json!({"type":"committed","uid":uid,"resource_version":resource_version,"generation":generation}),
        );
        return Ok(());
    }
    if task_uid.is_some()
        || preview
        || reviewed.is_some()
        || request_id.is_some()
        || source_revision.is_some()
    {
        return Err(usage("task and review options require a saved flow"));
    }
    let Some(pattern) = env.config.patterns.get(name) else {
        return Err(runtime_err(
            "unknown_pattern",
            format!("unknown pattern {name:?} (run `poimen pattern list`)"),
        ));
    };

    let base_task = task_parts.join(" ");
    let mut spawned = Vec::new();
    let mut first_pane: Option<poimen_domain::topology::PaneId> = None;
    let mut target_ws: Option<WorkspaceId> = workspace_override;

    for step in &pattern.steps {
        let step_task = match (base_task.is_empty(), step.task_hint.as_deref()) {
            (false, Some(h)) => format!("{base_task} ({h})"),
            (false, None) => base_task.clone(),
            (true, Some(h)) => h.to_string(),
            (true, None) => String::new(),
        };
        let spawned_val = spawn_role_inner(
            runtime_dir,
            env,
            SpawnRoleOpts {
                choices: BTreeMap::new(),
                role_name: &step.role,
                explicit_name: None,
                vendor_override: None,
                account: None,
                model_override: None,
                workspace_override: target_ws,
                no_worktree,
                shell_fallback,
                command_override: command_override.as_deref(),
                no_prompt_paste,
                task: &step_task,
            },
        )?;
        if target_ws.is_none()
            && let Some(ws_str) = spawned_val["workspace"].as_str()
        {
            target_ws = ws_str.parse().ok();
        }
        if first_pane.is_none()
            && let Some(p_str) = spawned_val["pane"].as_str()
        {
            first_pane = p_str.parse().ok();
        }
        spawned.push(spawned_val);
    }

    // Broadcast a durable team brief on the workspace bus so every spawned agent knows its peers & panes.
    let mut team_brief_id: Option<String> = None;
    if let (Some(ws), Some(from_pane)) = (target_ws, first_pane)
        && let Ok(mut client) = connect_daemon(runtime_dir)
    {
        let roster: Vec<String> = spawned
            .iter()
            .map(|a| {
                let name = a["agent"].as_str().unwrap_or("?");
                let role = a["role"].as_str().unwrap_or("?");
                let pane = a["pane"].as_str().unwrap_or("?");
                match a["worktree"].as_str() {
                    Some(wt) => format!("@{name} [{role}] pane={pane} worktree={wt}"),
                    None => format!("@{name} [{role}] pane={pane}"),
                }
            })
            .collect();
        let brief_payload = if base_task.is_empty() {
            format!(
                "Pattern `{}` launched. Roster: {}. Use `poimen agent whoami` and `poimen agent send --to <agent>` to coordinate.",
                pattern.name,
                roster.join(" | ")
            )
        } else {
            format!(
                "Pattern `{}` launched for task: {}. Roster: {}. Use `poimen agent whoami` and `poimen agent send --to <agent>` to coordinate.",
                pattern.name,
                base_task,
                roster.join(" | ")
            )
        };
        if let Ok(ResponseBody::MessageSent { message }) = client.call(RequestBody::SendMessage {
            workspace: ws,
            from: from_pane,
            to: None,
            kind: MessageKindInfo::Brief,
            payload: brief_payload,
        }) {
            team_brief_id = Some(message.id);
        }
    }

    print_json(&json!({
        "ok": true,
        "pattern": pattern.name,
        "workspace": target_ws.map(|w| w.to_string()),
        "team_brief_id": team_brief_id,
        "agents": spawned,
    }));
    Ok(())
}

pub fn run_role(args: &[String]) -> Result<(), CliError> {
    let Some(sub) = args.first().map(String::as_str) else {
        return Err(usage(
            "usage: poimen role <list|show|create|add-skill|remove-skill|delete|export|import> ...",
        ));
    };
    let rest = &args[1..];
    match sub {
        "list" => run_role_list(),
        "show" => run_role_show(rest),
        "create" => run_role_create(rest),
        "add-skill" => run_role_skill_mut(rest, true),
        "remove-skill" => run_role_skill_mut(rest, false),
        "delete" => run_role_delete(rest),
        "export" => run_role_export(rest),
        "import" => run_role_import(rest),
        other => Err(usage(format!("unknown role subcommand {other:?}"))),
    }
}

fn run_role_list() -> Result<(), CliError> {
    let env = load_env()?;
    let roles: Vec<Value> = env
        .config
        .roles
        .values()
        .map(|r| {
            let resolved = resolve_vendor_for_role(
                r,
                &env.config.roles,
                &env.config.vendors,
                None,
                None,
                false,
            )
            .ok();
            let effective_skills: Vec<String> =
                effective_skills_for_role(r, &env.catalog, &env.config.skills, Some(&env.cwd))
                    .into_iter()
                    .map(|s| s.name)
                    .collect();
            json!({
                "name": r.name,
                "vendor": r.vendor,
                "model": r.model,
                "resolved_vendor": resolved.as_ref().map(|rv| rv.vendor.name.as_str()),
                "fallback": r.fallback,
                "must_differ_from": r.must_differ_from,
                "worktree": r.worktree,
                "can_spawn": r.can_spawn,
                "resource_role": r.resource_role.as_str(),
                "permission_ceiling": r.permission_ceiling.as_str(),
                "read_only_default": r.read_only_default,
                "skills": r.skills,
                "required_capabilities": r.required_capabilities,
                "effective_skills": effective_skills,
                "builtin": r.builtin,
            })
        })
        .collect();
    print_json(&json!({ "ok": true, "roles": roles }));
    Ok(())
}

fn run_role_show(args: &[String]) -> Result<(), CliError> {
    let name = args
        .first()
        .ok_or_else(|| usage("usage: poimen role show <NAME>"))?;
    let env = load_env()?;
    let Some(r) = env.config.roles.get(name) else {
        return Err(runtime_err(
            "unknown_role",
            format!("unknown role {name:?}"),
        ));
    };
    let effective_skills: Vec<String> =
        effective_skills_for_role(r, &env.catalog, &env.config.skills, Some(&env.cwd))
            .into_iter()
            .map(|s| s.name)
            .collect();
    print_json(&json!({
        "ok": true,
        "role": {
            "name": r.name,
            "vendor": r.vendor,
            "model": r.model,
            "fallback": r.fallback,
            "must_differ_from": r.must_differ_from,
            "worktree": r.worktree,
            "can_spawn": r.can_spawn,
            "resource_role": r.resource_role.as_str(),
            "permission_ceiling": r.permission_ceiling.as_str(),
            "read_only_default": r.read_only_default,
            "skills": r.skills,
                "required_capabilities": r.required_capabilities,
            "effective_skills": effective_skills,
            "prompt": r.prompt,
            "builtin": r.builtin,
        }
    }));
    Ok(())
}

fn run_role_create(args: &[String]) -> Result<(), CliError> {
    let name = args
        .first()
        .ok_or_else(|| {
            usage(
                "usage: poimen role create <NAME> [--vendor <V>] [--model <M>] [--worktree] [--can-spawn] [--resource-role <lead|active|worker|idle>] [--skill <S>...] [--prompt <TEXT>] [--project|--user]",
            )
        })?
        .clone();
    validate_slug(&name).map_err(usage)?;

    let mut vendor = "claude".to_string();
    let mut model: Option<String> = None;
    let mut fallback: Vec<String> = Vec::new();
    let mut must_differ_from: Option<String> = None;
    let mut worktree = false;
    let mut can_spawn = false;
    let mut resource_role = RoleResourceTier::Worker;
    let mut permission_ceiling = PermissionCeiling::Edit;
    let mut read_only_default = false;
    let mut skills: Vec<String> = Vec::new();
    let mut prompt: Option<String> = None;
    let mut project_scope = false;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--vendor" => {
                vendor = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--vendor requires a vendor name"))?
                    .clone();
                i += 2;
            }
            "--model" => {
                model = Some(
                    args.get(i + 1)
                        .ok_or_else(|| usage("--model requires a model name"))?
                        .clone(),
                );
                i += 2;
            }
            "--fallback" => {
                let raw = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--fallback requires comma-separated vendors"))?;
                fallback = raw
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                i += 2;
            }
            "--must-differ-from" => {
                must_differ_from = Some(
                    args.get(i + 1)
                        .ok_or_else(|| usage("--must-differ-from requires a role name"))?
                        .clone(),
                );
                i += 2;
            }
            "--worktree" => {
                worktree = true;
                i += 1;
            }
            "--can-spawn" => {
                can_spawn = true;
                i += 1;
            }
            "--resource-role" => {
                let raw = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--resource-role requires lead|active|worker|idle"))?;
                resource_role = RoleResourceTier::parse_str(raw)
                    .ok_or_else(|| usage(format!("invalid --resource-role {raw:?}")))?;
                i += 2;
            }
            "--permission-ceiling" => {
                let raw = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--permission-ceiling requires deny|ask|edit|full"))?;
                permission_ceiling = PermissionCeiling::parse_str(raw)
                    .ok_or_else(|| usage(format!("invalid --permission-ceiling {raw:?}")))?;
                i += 2;
            }
            "--read-only" => {
                read_only_default = true;
                i += 1;
            }
            "--skill" => {
                let raw = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--skill requires a skill name"))?;
                for s in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    skills.push(s.to_string());
                }
                i += 2;
            }
            "--prompt" => {
                prompt = Some(
                    args.get(i + 1)
                        .ok_or_else(|| usage("--prompt requires text"))?
                        .clone(),
                );
                i += 2;
            }
            "--project" => {
                project_scope = true;
                i += 1;
            }
            "--user" => {
                project_scope = false;
                i += 1;
            }
            other => return Err(usage(format!("unknown role create option {other:?}"))),
        }
    }

    let env = load_env()?;
    if !env.config.vendors.contains_key(&vendor) {
        return Err(runtime_err(
            "unknown_vendor",
            format!("unknown vendor {vendor:?}"),
        ));
    }
    for sk in &skills {
        if !env.catalog.contains_key(sk) {
            return Err(runtime_err(
                "unknown_skill",
                format!("unknown skill {sk:?} (create it first with `poimen skill create {sk}`)"),
            ));
        }
    }

    let role = RoleSpec {
        required_capabilities: Vec::new(),
        name: name.clone(),
        vendor,
        model,
        fallback,
        must_differ_from,
        worktree,
        can_spawn,
        resource_role,
        permission_ceiling,
        read_only_default,
        skills,
        prompt,
        builtin: false,
    };
    let target_toml = if project_scope {
        env.cwd.join(".poimen").join("config.toml")
    } else {
        user_file(&env.config_root)
    };
    if project_scope {
        upsert_project_roles(&env.config_root, &target_toml, std::slice::from_ref(&role))
    } else {
        upsert_role_in_toml(&target_toml, &role)
    }
    .map_err(|e| runtime_err("write_failed", e.to_string()))?;

    print_json(&json!({
        "ok": true,
        "role": role.name,
        "path": target_toml.display().to_string(),
        "scope": if project_scope { "project" } else { "user" },
    }));
    Ok(())
}

fn run_role_skill_mut(args: &[String], add: bool) -> Result<(), CliError> {
    let verb = if add { "add-skill" } else { "remove-skill" };
    let (Some(role_name), Some(skill_name)) = (args.first(), args.get(1)) else {
        return Err(usage(format!(
            "usage: poimen role {verb} <ROLE> <SKILL> [--project|--user]"
        )));
    };
    let project_scope = args.iter().any(|a| a == "--project");
    let env = load_env()?;
    let Some(role) = env.config.roles.get(role_name) else {
        return Err(runtime_err(
            "unknown_role",
            format!("unknown role {role_name:?}"),
        ));
    };
    if add && !env.catalog.contains_key(skill_name) {
        return Err(runtime_err(
            "unknown_skill",
            format!("unknown skill {skill_name:?}"),
        ));
    }
    let target_toml = if project_scope {
        env.cwd.join(".poimen").join("config.toml")
    } else {
        user_file(&env.config_root)
    };
    let skills = mutate_role_skill_in_toml(&target_toml, role, skill_name, add)
        .map_err(|e| runtime_err("write_failed", e.to_string()))?;

    print_json(&json!({
        "ok": true,
        "role": role_name,
        "skills": skills,
        "path": target_toml.display().to_string(),
        "takes_effect": TAKES_EFFECT,
    }));
    Ok(())
}

fn run_role_delete(args: &[String]) -> Result<(), CliError> {
    let name = args
        .first()
        .ok_or_else(|| usage("usage: poimen role delete <NAME> [--project|--user]"))?;
    let project_scope = args.iter().any(|a| a == "--project");
    let env = load_env()?;
    let target_toml = if project_scope {
        env.cwd.join(".poimen").join("config.toml")
    } else {
        user_file(&env.config_root)
    };
    let removed = delete_role_in_toml(&target_toml, name)
        .map_err(|e| runtime_err("write_failed", e.to_string()))?;
    print_json(&json!({
        "ok": true,
        "role": name,
        "removed": removed,
        "path": target_toml.display().to_string(),
    }));
    Ok(())
}

fn run_role_export(args: &[String]) -> Result<(), CliError> {
    let name = args
        .first()
        .ok_or_else(|| usage("usage: poimen role export <NAME> [--out <FILE>]"))?;
    let mut out_path: Option<PathBuf> = None;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--out" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--out requires a file path"))?;
                out_path = Some(PathBuf::from(v));
                i += 2;
            }
            other => return Err(usage(format!("unknown role export option {other:?}"))),
        }
    }
    let env = load_env()?;
    let Some(role) = env.config.roles.get(name) else {
        return Err(runtime_err(
            "unknown_role",
            format!("unknown role {name:?}"),
        ));
    };
    let toml_text = export_role_toml(role).map_err(|e| runtime_err("export_failed", e))?;
    if let Some(path) = out_path {
        poimen_config::catalog::export_new(&path, toml_text.as_bytes())
            .map_err(|e| runtime_err("write_failed", e))?;
        print_json(&json!({
            "ok": true,
            "role": name,
            "path": path.display().to_string(),
        }));
    } else {
        print_json(&json!({
            "ok": true,
            "role": name,
            "toml": toml_text,
        }));
    }
    Ok(())
}

fn run_role_import(args: &[String]) -> Result<(), CliError> {
    let mut command = vec!["import".into(), "role".into()];
    command.extend_from_slice(args);
    run_catalog(&command, true)
}

pub fn run_catalog(args: &[String], legacy: bool) -> Result<(), CliError> {
    use poimen_config::catalog::{self, Review};
    let mut words = Vec::with_capacity(args.len());
    let mut accept: Option<&str> = None;
    let mut saw_preview = false;
    let mut idx = 0;
    while idx < args.len() {
        match args[idx].as_str() {
            "--accept" => {
                if accept.is_some() || saw_preview || idx + 1 >= args.len() {
                    return Err(usage(format!(
                        "usage: poimen {} [--accept RECEIPT]",
                        catalog::USAGE
                    )));
                }
                accept = Some(args[idx + 1].as_str());
                idx += 2;
            }
            "--preview" => {
                if accept.is_some() || saw_preview {
                    return Err(usage(format!(
                        "usage: poimen {} [--accept RECEIPT]",
                        catalog::USAGE
                    )));
                }
                saw_preview = true;
                idx += 1;
            }
            _ => {
                words.push(args[idx].clone());
                idx += 1;
            }
        }
    }
    if saw_preview
        && !legacy
        && !matches!(
            words.first().map(String::as_str),
            Some("import" | "copy" | "assign")
        )
    {
        return Err(usage(format!(
            "usage: poimen {} [--accept RECEIPT]",
            catalog::USAGE
        )));
    }
    let review = match (accept, saw_preview, legacy) {
        (Some(receipt), _, _) => Review::Accept(receipt),
        (None, true, _) => Review::Preview,
        (None, false, true) => Review::NewRolesOnly,
        (None, false, false) => Review::Preview,
    };
    let root = config_root(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
    .map_err(|e| runtime_err("config_root_error", e.to_string()))?;
    let cwd = std::env::current_dir().map_err(|e| runtime_err("invalid_cwd", e.to_string()))?;
    let report = catalog::run(&root, &cwd, &words, review).map_err(|e| {
        if e == catalog::USAGE {
            usage(format!("usage: poimen {e} [--accept RECEIPT]"))
        } else {
            runtime_err("catalog_error", e)
        }
    })?;
    let mut value = json!(report);
    value["ok"] = json!(true);
    print_json(&value);
    Ok(())
}

/// Each agent gets a private copy of its skills when it starts, so a change
/// never reaches an agent that is already running (#550).
const TAKES_EFFECT: &str = "next_start";

pub fn run_skill(args: &[String]) -> Result<(), CliError> {
    let Some(sub) = args.first().map(String::as_str) else {
        return Err(usage(
            "usage: poimen skill <list|show|create|attach|global|disable|reset|explain> ...",
        ));
    };
    let rest = &args[1..];
    match sub {
        "list" => run_skill_list(),
        "show" => run_skill_show(rest),
        "create" => run_skill_create(rest),
        "attach" => run_skill_attach(rest),
        "global" => run_skill_toggle_list(rest, "global"),
        "disable" => run_skill_toggle_list(rest, "disabled"),
        "reset" => run_skill_reset(rest),
        "explain" => run_skill_explain(rest),
        other => Err(usage(format!("unknown skill subcommand {other:?}"))),
    }
}

fn run_skill_list() -> Result<(), CliError> {
    let env = load_env()?;
    let skills: Vec<Value> = env
        .catalog
        .values()
        .map(|s| {
            json!({
                "name": s.name,
                "description": s.description,
                "tier": s.tier.as_str(),
                "global": s.is_global,
                "disabled": s.is_disabled,
                "path": s.path.as_ref().map(|p| p.display().to_string()),
                "shadowed_tiers": s.shadowed_tiers.iter().map(|t| t.as_str()).collect::<Vec<_>>(),
            })
        })
        .collect();
    print_json(&json!({ "ok": true, "skills": skills }));
    Ok(())
}

fn run_skill_show(args: &[String]) -> Result<(), CliError> {
    let name = args
        .first()
        .ok_or_else(|| usage("usage: poimen skill show <NAME>"))?;
    let env = load_env()?;
    let Some(s) = env.catalog.get(name) else {
        return Err(runtime_err(
            "unknown_skill",
            format!("unknown skill {name:?}"),
        ));
    };
    print_json(&json!({
        "ok": true,
        "skill": {
            "name": s.name,
            "description": s.description,
            "tier": s.tier.as_str(),
            "global": s.is_global,
            "disabled": s.is_disabled,
            "path": s.path.as_ref().map(|p| p.display().to_string()),
            "body": s.body,
        }
    }));
    Ok(())
}

fn run_skill_create(args: &[String]) -> Result<(), CliError> {
    let name = args
        .first()
        .ok_or_else(|| {
            usage(
                "usage: poimen skill create <NAME> [--description <TEXT>] [--body <TEXT>] [--role <ROLE>] [--project|--user] [--global]",
            )
        })?
        .clone();
    validate_slug(&name).map_err(usage)?;

    let mut description = String::new();
    let mut body: Option<String> = None;
    let mut attach_role: Option<String> = None;
    let mut project_scope = false;
    let mut make_global = false;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--description" => {
                description = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--description requires text"))?
                    .clone();
                i += 2;
            }
            "--body" => {
                body = Some(
                    args.get(i + 1)
                        .ok_or_else(|| usage("--body requires markdown text"))?
                        .clone(),
                );
                i += 2;
            }
            "--role" => {
                attach_role = Some(
                    args.get(i + 1)
                        .ok_or_else(|| usage("--role requires a role name"))?
                        .clone(),
                );
                i += 2;
            }
            "--project" | "--repo" => {
                project_scope = true;
                i += 1;
            }
            "--user" => {
                project_scope = false;
                i += 1;
            }
            "--global" => {
                make_global = true;
                i += 1;
            }
            other => return Err(usage(format!("unknown skill create option {other:?}"))),
        }
    }

    let env = load_env()?;
    let base_dir = if project_scope {
        project_skills_dir(&env.cwd)
    } else {
        user_skills_dir(&env.config_root)
    };
    if let Some(role) = &attach_role
        && !env.config.roles.contains_key(role)
    {
        return Err(runtime_err(
            "unknown_role",
            format!("unknown role {role:?}"),
        ));
    }
    if project_scope
        && (env.catalog.get(&name).is_some_and(|s| s.is_global)
            || env.config.skills.global.contains(&name))
    {
        return Err(runtime_err(
            "global_skill",
            "a project cannot replace a global skill",
        ));
    }
    if make_global && project_scope {
        return Err(usage("--global requires user scope"));
    }
    let target_dir = if make_global {
        base_dir.join("_global")
    } else {
        base_dir
    };
    let path = create_skill_file(&target_dir, &name, &description, body.as_deref())
        .map_err(|e| runtime_err("write_failed", e.to_string()))?;

    let mut attached_to: Option<String> = None;
    if let Some(ref role_name) = attach_role {
        let role = &env.config.roles[role_name];
        let cfg_path = if project_scope {
            env.cwd.join(".poimen").join("config.toml")
        } else {
            user_file(&env.config_root)
        };
        mutate_role_skill_in_toml(&cfg_path, role, &name, true)
            .map_err(|e| runtime_err("write_failed", e.to_string()))?;
        attached_to = Some(role_name.clone());
    }

    print_json(&json!({
        "ok": true,
        "skill": name,
        "path": path.display().to_string(),
        "scope": if project_scope { "project" } else { "user" },
        "global": make_global,
        "attached_role": attached_to,
        "takes_effect": TAKES_EFFECT,
    }));
    Ok(())
}

fn run_skill_attach(args: &[String]) -> Result<(), CliError> {
    let skill = args.first().ok_or_else(|| {
        usage("usage: poimen skill attach <SKILL> --role <ROLE> [--project|--user]")
    })?;
    let mut role_name: Option<String> = None;
    let mut project_scope = false;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--role" => {
                role_name = Some(
                    args.get(i + 1)
                        .ok_or_else(|| usage("--role requires a role name"))?
                        .clone(),
                );
                i += 2;
            }
            "--project" => {
                project_scope = true;
                i += 1;
            }
            "--user" => {
                project_scope = false;
                i += 1;
            }
            other => return Err(usage(format!("unknown skill attach option {other:?}"))),
        }
    }
    let role_name = role_name.ok_or_else(|| usage("skill attach requires --role <ROLE>"))?;
    let mut fwd = vec![role_name, skill.clone()];
    if project_scope {
        fwd.push("--project".into());
    }
    run_role_skill_mut(&fwd, true)
}

fn run_skill_toggle_list(args: &[String], field: &str) -> Result<(), CliError> {
    let verb = if field == "global" {
        "global"
    } else {
        "disable"
    };
    let skill = args.first().ok_or_else(|| {
        usage(format!(
            "usage: poimen skill {verb} <SKILL> [--off] [--project|--user]"
        ))
    })?;
    let off = args.iter().any(|a| a == "--off");
    let project_scope = args.iter().any(|a| a == "--project");
    let env = load_env()?;
    if field == "global"
        && (project_scope
            || (!off
                && env
                    .catalog
                    .get(skill)
                    .is_some_and(|s| s.tier == poimen_config::SkillTier::Project)))
    {
        return Err(usage(
            "review and install the skill in user scope before making it global",
        ));
    }
    if !off && !env.catalog.contains_key(skill) {
        return Err(runtime_err(
            "unknown_skill",
            format!("unknown skill {skill:?}"),
        ));
    }
    let cfg_path = if project_scope {
        env.cwd.join(".poimen").join("config.toml")
    } else {
        user_file(&env.config_root)
    };
    let list = mutate_skills_list_in_toml(&cfg_path, field, skill, !off)
        .map_err(|e| runtime_err("write_failed", e.to_string()))?;
    print_json(&json!({
        "ok": true,
        "field": field,
        "items": list,
        "path": cfg_path.display().to_string(),
        "takes_effect": TAKES_EFFECT,
    }));
    Ok(())
}

fn run_skill_reset(args: &[String]) -> Result<(), CliError> {
    let skill = args
        .first()
        .ok_or_else(|| usage("usage: poimen skill reset <SKILL> [--project|--user]"))?;
    let project_scope = args.iter().any(|a| a == "--project");
    let env = load_env()?;
    let dir = if project_scope {
        project_skills_dir(&env.cwd)
    } else {
        user_skills_dir(&env.config_root)
    };
    let removed = reset_or_delete_skill_dir(&dir, skill)
        .map_err(|e| runtime_err("reset_failed", e.to_string()))?;
    print_json(&json!({
        "ok": true,
        "skill": skill,
        "removed_override": removed,
        "scope": if project_scope { "project" } else { "user" },
        "takes_effect": TAKES_EFFECT,
    }));
    Ok(())
}

fn run_skill_explain(args: &[String]) -> Result<(), CliError> {
    let skill = args
        .first()
        .ok_or_else(|| usage("usage: poimen skill explain <SKILL>"))?;
    let env = load_env()?;
    let Some(doc) = env.catalog.get(skill) else {
        return Err(runtime_err(
            "unknown_skill",
            format!("unknown skill {skill:?}"),
        ));
    };
    let attached_roles: Vec<String> = env
        .config
        .roles
        .values()
        .filter(|r| r.skills.iter().any(|s| s == skill))
        .map(|r| r.name.clone())
        .collect();
    print_json(&json!({
        "ok": true,
        "skill": doc.name,
        "winning_tier": doc.tier.as_str(),
        "path": doc.path.as_ref().map(|p| p.display().to_string()),
        "shadowed_tiers": doc.shadowed_tiers.iter().map(|t| t.as_str()).collect::<Vec<_>>(),
        "global": doc.is_global,
        "disabled": doc.is_disabled,
        "attached_roles": attached_roles,
    }));
    Ok(())
}

/// Launch a role-based agent (`poimen spawn <ROLE> [--skill NAME|--no-skill NAME]... [TASK...]`) with vendor resolution,
/// optional isolated git worktree, private `0700`/`0600` skills bundle, and durable registration.
pub fn run_spawn(runtime_dir: &Path, args: &[String]) -> Result<(), CliError> {
    let Some(role_name) = args.first().filter(|a| !a.starts_with('-')) else {
        return Err(usage(
            "usage: poimen spawn <ROLE> [TASK...] [--name <ID>] [--vendor <V>] [--model <M>] [--workspace <W>] [--account <ALIAS|ID>] [--cwd <DIR>] [--no-worktree] [--shell-fallback] [--command <CMD>]",
        ));
    };

    let mut choices = BTreeMap::new();
    let mut explicit_name: Option<String> = None;
    let mut vendor_override: Option<String> = None;
    let mut account: Option<String> = None;
    let mut model_override: Option<String> = None;
    let mut workspace_override: Option<WorkspaceId> = None;
    let mut cwd_override: Option<PathBuf> = None;
    let mut no_worktree = false;
    let mut shell_fallback = false;
    let mut command_override: Option<String> = None;
    let mut no_prompt_paste = false;
    let mut task_parts: Vec<String> = Vec::new();

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            flag @ ("--skill" | "--no-skill") => {
                let name = args
                    .get(i + 1)
                    .ok_or_else(|| usage(format!("{flag} requires a skill name")))?;
                validate_slug(name).map_err(usage)?;
                choices.insert(name.clone(), flag == "--skill");
                i += 2;
            }
            "--name" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--name requires an agent name"))?;
                validate_slug(v).map_err(usage)?;
                explicit_name = Some(v.clone());
                i += 2;
            }
            "--vendor" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--vendor requires a vendor name"))?;
                vendor_override = Some(v.clone());
                i += 2;
            }
            "--account" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--account requires an account alias or id"))?;
                account = Some(v.clone());
                i += 2;
            }
            "--model" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--model requires a model name"))?;
                model_override = Some(v.clone());
                i += 2;
            }
            "--workspace" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--workspace requires a workspace id"))?;
                workspace_override = Some(
                    v.parse()
                        .map_err(|e| usage(format!("invalid --workspace {v:?}: {e}")))?,
                );
                i += 2;
            }
            "--cwd" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--cwd requires a directory path"))?;
                cwd_override = Some(PathBuf::from(v));
                i += 2;
            }
            "--no-worktree" => {
                no_worktree = true;
                i += 1;
            }
            "--shell-fallback" => {
                shell_fallback = true;
                i += 1;
            }
            "--command" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--command requires an executable path or name"))?;
                command_override = Some(v.clone());
                i += 2;
            }
            "--no-prompt-paste" => {
                no_prompt_paste = true;
                i += 1;
            }
            other if other.starts_with('-') => {
                return Err(usage(format!("unknown spawn option {other:?}")));
            }
            other => {
                task_parts.push(other.to_string());
                i += 1;
            }
        }
    }

    let env = load_env_at(cwd_override.as_deref())?;
    let task = task_parts.join(" ");
    let val = spawn_role_inner(
        runtime_dir,
        &env,
        SpawnRoleOpts {
            role_name,
            choices,
            explicit_name: explicit_name.as_deref(),
            vendor_override: vendor_override.as_deref(),
            account: account.as_deref(),
            model_override: model_override.as_deref(),
            workspace_override,
            no_worktree,
            shell_fallback,
            command_override: command_override.as_deref(),
            no_prompt_paste,
            task: &task,
        },
    )?;
    print_json(&val);
    Ok(())
}

struct SpawnRoleOpts<'a> {
    choices: BTreeMap<String, bool>,
    role_name: &'a str,
    explicit_name: Option<&'a str>,
    vendor_override: Option<&'a str>,
    /// An alias or id of a registered account (#474).
    account: Option<&'a str>,
    model_override: Option<&'a str>,
    workspace_override: Option<WorkspaceId>,
    no_worktree: bool,
    shell_fallback: bool,
    command_override: Option<&'a str>,
    no_prompt_paste: bool,
    task: &'a str,
}

fn spawn_role_inner(
    runtime_dir: &Path,
    env: &LoadedEnv,
    opts: SpawnRoleOpts<'_>,
) -> Result<Value, CliError> {
    let Some(role) = env.config.roles.get(opts.role_name) else {
        return Err(runtime_err(
            "unknown_role",
            format!(
                "unknown role {:?} (run `poimen role list` to see available roles)",
                opts.role_name
            ),
        ));
    };

    // Resolve vendor & executable argv.
    let mut used_fallback = false;
    let mut used_shell_fallback = false;
    let mut cross_review_note: Option<String> = None;
    let (vendor_name, model, program, prog_args) = if let Some(cmd) = opts.command_override {
        let resolved = resolve_vendor_for_role(
            role,
            &env.config.roles,
            &env.config.vendors,
            opts.vendor_override,
            opts.model_override,
            false,
        )
        .ok();
        let v_name = resolved
            .as_ref()
            .map(|r| r.vendor.name.clone())
            .unwrap_or_else(|| role.vendor.clone());
        let mdl = opts
            .model_override
            .map(str::to_owned)
            .or_else(|| resolved.and_then(|r| r.model));
        (v_name, mdl, cmd.to_string(), Vec::new())
    } else {
        match resolve_vendor_for_role(
            role,
            &env.config.roles,
            &env.config.vendors,
            opts.vendor_override,
            opts.model_override,
            true,
        ) {
            Ok(resolved) => {
                used_fallback = resolved.used_fallback;
                cross_review_note = resolved.cross_review_note;
                let mut argv = resolved.vendor.args.clone();
                if let (Some(flag), Some(mdl)) = (&resolved.vendor.model_flag, &resolved.model) {
                    argv.push(flag.clone());
                    argv.push(mdl.clone());
                }
                (
                    resolved.vendor.name,
                    resolved.model,
                    resolved.vendor.command,
                    argv,
                )
            }
            Err(_) if opts.shell_fallback => {
                used_shell_fallback = true;
                let shell = std::env::var("SHELL")
                    .ok()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "sh".to_string());
                (
                    role.vendor.clone(),
                    opts.model_override
                        .map(str::to_owned)
                        .or_else(|| role.model.clone()),
                    shell,
                    Vec::new(),
                )
            }
            Err(msg) => {
                return Err(runtime_err(
                    "no_available_vendor",
                    format!("{msg}; install a vendor CLI on PATH or pass --shell-fallback"),
                ));
            }
        }
    };

    let plan = poimen_daemon::adapters::Plan::check(
        &env.config,
        role,
        &vendor_name,
        used_shell_fallback || opts.command_override.is_some(),
    )
    .map_err(|e| runtime_err("missing_capability", e))?
    .with_skills(opts.choices);
    let mut client = connect_daemon(runtime_dir)?;
    let existing_sessions = list_sessions(&mut client)?;
    let target_ws: WorkspaceId = if let Some(ws) = opts.workspace_override {
        ws
    } else if let Some(env_ws) = std::env::var("POIMEN_WORKSPACE_ID")
        .ok()
        .and_then(|s| s.parse().ok())
    {
        env_ws
    } else if let Some(ws) = existing_sessions
        .iter()
        .find_map(|s| s.topology.as_ref().map(|t| t.workspace))
    {
        ws
    } else {
        match client
            .call(RequestBody::CreateWorkspace)
            .map_err(|e| runtime_err("daemon_error", e))?
        {
            ResponseBody::WorkspaceCreated { workspace } => workspace,
            ResponseBody::Error { code, message } => return Err(daemon_err(code, &message)),
            other => {
                return Err(runtime_err(
                    "unexpected_response",
                    format!("unexpected create_workspace reply: {other:?}"),
                ));
            }
        }
    };

    let existing_agents = list_agents(&mut client, Some(target_ws))?;
    let agent_name = if let Some(name) = opts.explicit_name {
        if existing_agents.iter().any(|a| a.name == name) {
            return Err(runtime_err(
                "duplicate_agent_name",
                format!("agent name {name:?} already exists in workspace {target_ws}"),
            ));
        }
        name.to_string()
    } else {
        let mut n = 1usize;
        loop {
            let candidate = format!("{}-{n}", role.name);
            if !existing_agents.iter().any(|a| a.name == candidate) {
                break candidate;
            }
            n += 1;
        }
    };

    let base_cwd = env.cwd.clone();
    let (effective_cwd, worktree_path, worktree_branch) = if role.worktree && !opts.no_worktree {
        match maybe_create_git_worktree(&base_cwd, &agent_name) {
            Ok(Some((wt_path, branch))) => (wt_path.clone(), Some(wt_path), Some(branch)),
            Ok(None) => (base_cwd.clone(), None, None),
            Err(e) => return Err(runtime_err("worktree_failed", e)),
        }
    } else {
        (base_cwd.clone(), None, None)
    };

    // P70 (#343): if the project defines `[worktree.setup]`, run it inside a managed session
    // BEFORE launching the agent. If setup is unapproved, denied by memory admission, timed out,
    // or fails, do NOT launch the agent and keep the worktree intact for inspection.
    if let Some(ref wt_path) = worktree_path
        && env.config.worktree.setup.is_some()
    {
        match client
            .call(RequestBody::WorktreeScriptRun {
                cwd: base_cwd.display().to_string(),
                worktree: wt_path.display().to_string(),
                kind: "setup".into(),
                workspace: Some(target_ws),
                tab: None,
            })
            .map_err(|e| {
                runtime_err(
                    "worktree_setup_failed",
                    format!(
                        "worktree setup failed (worktree kept at {} for inspection): {e}",
                        wt_path.display()
                    ),
                )
            })? {
            ResponseBody::WorktreeScriptResult {
                exit_code: Some(0),
                timed_out: false,
                ..
            } => {}
            ResponseBody::WorktreeScriptResult {
                session_id,
                exit_code,
                timed_out,
                output_tail,
                ..
            } => {
                let tail = if output_tail.is_empty() {
                    String::new()
                } else {
                    format!("\n{output_tail}")
                };
                return Err(runtime_err(
                    "worktree_setup_failed",
                    format!(
                        "worktree setup failed (session={session_id}, exit={exit_code:?}, timed_out={timed_out}); agent not started and worktree kept at {} for inspection{tail}",
                        wt_path.display()
                    ),
                ));
            }
            ResponseBody::Error { code, message } => {
                return Err(runtime_err(
                    "worktree_setup_failed",
                    format!(
                        "worktree setup refused ({code:?}: {message}); agent not started and worktree kept at {} for inspection",
                        wt_path.display()
                    ),
                ));
            }
            other => {
                return Err(runtime_err(
                    "worktree_setup_failed",
                    format!(
                        "unexpected worktree setup reply ({other:?}); agent not started and worktree kept at {} for inspection",
                        wt_path.display()
                    ),
                ));
            }
        }
    }

    // Explicit, then the workspace preference, then the provider default.
    let account = poimen_config::accounts::resolve(
        &env.config_root,
        &vendor_name,
        opts.account,
        Some(&target_ws.to_string()),
    )
    .map_err(|code| {
        let hint = match code {
            "account_required" => format!(
                "several {vendor_name} accounts and none is the default: pass --account or run poimen account default ALIAS"
            ),
            "account_provider_mismatch" => format!("that account is not a {vendor_name} account"),
            "account_unavailable" => "that account is unlinked".into(),
            "account_unisolated" => format!("Poimen cannot select another {vendor_name} profile"),
            _ => "check poimen account list".into(),
        };
        abandon(&worktree_path, &worktree_branch, runtime_err(code, hint))
    })?;
    let account_out = account
        .as_ref()
        .map(|a| json!({ "id": a.id, "alias": a.alias }));
    let plan = plan.with_account(account);
    let prepared = plan
        .prepare(
            runtime_dir,
            Some(&env.config_root),
            Some(&effective_cwd),
            worktree_path.as_deref(),
            &agent_name,
            model.as_deref(),
            program,
            prog_args,
            (!opts.no_prompt_paste).then_some(opts.task),
        )
        .map_err(|e| {
            abandon(
                &worktree_path,
                &worktree_branch,
                runtime_err("skills_bundle_failed", e.to_string()),
            )
        })?;
    let bundle_dir = prepared.directory;

    // Allocate a dedicated tab in the target workspace for the spawned role agent.
    let target_tab = match client
        .call(RequestBody::CreateTab {
            workspace: target_ws,
        })
        .map_err(|e| {
            abandon(
                &worktree_path,
                &worktree_branch,
                runtime_err("daemon_error", e),
            )
        })? {
        ResponseBody::TabCreated { tab } => tab,
        ResponseBody::Error { code, message } => {
            return Err(abandon(
                &worktree_path,
                &worktree_branch,
                daemon_err(code, &message),
            ));
        }
        other => {
            return Err(abandon(
                &worktree_path,
                &worktree_branch,
                runtime_err(
                    "unexpected_response",
                    format!("unexpected create_tab reply: {other:?}"),
                ),
            ));
        }
    };

    let created = match client
        .call(RequestBody::CreateAgent {
            policy: Box::new(prepared.policy),
            program: prepared.launch.program,
            args: prepared.launch.args,
            cwd: Some(effective_cwd.display().to_string()),
            workspace: Some(target_ws),
            tab: Some(target_tab),
            extra_env: prepared.env,
        })
        .map_err(|e| {
            abandon(
                &worktree_path,
                &worktree_branch,
                runtime_err("daemon_error", e),
            )
        })? {
        ResponseBody::Created { info } => info,
        ResponseBody::Error { code, message } => {
            return Err(abandon(
                &worktree_path,
                &worktree_branch,
                daemon_err(code, &message),
            ));
        }
        other => {
            return Err(abandon(
                &worktree_path,
                &worktree_branch,
                runtime_err(
                    "unexpected_response",
                    format!("unexpected create reply: {other:?}"),
                ),
            ));
        }
    };
    let topo = created
        .topology
        .ok_or_else(|| runtime_err("missing_topology", "created session lacks topology"))?;

    let wt_str = worktree_path.as_ref().map(|p| p.display().to_string());
    let mut prompt_sent = prepared.task_delivered;
    if let Some(text) = prepared.first_prompt.as_deref()
        && !used_shell_fallback
        && opts.command_override.is_none()
        && !opts.no_prompt_paste
    {
        thread::sleep(Duration::from_millis(80));
        let payload = poimen_local::bracketed_paste(text);
        prompt_sent = holder_write(runtime_dir, created.id, payload).is_ok();
    }

    let child_pid = read_meta(&session_dir(runtime_dir, created.id))
        .ok()
        .map(|m| m.child_pid);

    Ok(json!({
        "ok": true,
        "agent": agent_name,
        "role": role.name,
        "vendor": vendor_name,
        "account": account_out,
        "model": model,
        "resource_role": role.resource_role.as_str(),
        "permission_ceiling": role.permission_ceiling.as_str(),
        "read_only_default": role.read_only_default,
        "used_fallback": used_fallback,
        "used_shell_fallback": used_shell_fallback,
        "cross_review_note": cross_review_note,
        "session": created.id.to_string(),
        "workspace": topo.workspace.to_string(),
        "tab": topo.tab.to_string(),
        "pane": topo.pane.to_string(),
        "child_pid": child_pid,
        "cwd": effective_cwd.display().to_string(),
        "worktree": wt_str,
        "worktree_branch": worktree_branch,
        "skills_dir": bundle_dir.display().to_string(),
        "skills": prepared.skills,
        "delivery": prepared.delivery,
        "prompt_sent": prompt_sent,
    }))
}
