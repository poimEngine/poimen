//! Scriptable JSON CLI for `poimen vendor`, `poimen role`, `poimen skill` (#120) and `poimen spawn` (#121).

use crate::json_cli::{
    CliError, connect_daemon, daemon_err, holder_write, list_agents, list_sessions,
};
use poimen_config::{
    Config, PermissionCeiling, RoleResourceTier, RoleSpec, SkillDoc, config_root,
    create_skill_file, delete_role_in_toml, effective_skills_for_role, export_role_toml,
    is_command_on_path, load as load_config, load_skill_catalog, mutate_role_skill_in_toml,
    mutate_skills_list_in_toml, parse_imported_roles_toml, probe_machine_presence,
    project_skills_dir, render_pattern_ascii_tree, reset_or_delete_skill_dir,
    resolve_vendor_for_role, upsert_role_in_toml, user_file, user_skills_dir,
    validate_roles_and_vendors, validate_slug, write_session_skills_bundle,
};
use poimen_daemon::{current_uid, read_meta, session_dir};
use poimen_domain::topology::WorkspaceId;
use poimen_protocol::{MessageKindInfo, RequestBody, ResponseBody};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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
    let root = config_root(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
    .map_err(|e| runtime_err("config_root_error", e.to_string()))?;
    let euid = current_uid().map_err(|e| runtime_err("uid_error", e.to_string()))?;
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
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
            let available = !v.disabled && is_command_on_path(&v.command);
            json!({
                "name": v.name,
                "command": v.command,
                "default_model": v.default_model,
                "skills_mode": v.skills_mode.as_str(),
                "disabled": v.disabled,
                "available": available,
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

pub fn run_pattern(runtime_dir: &Path, args: &[String]) -> Result<(), CliError> {
    let Some(sub) = args.first().map(String::as_str) else {
        return Err(usage(
            "usage: poimen pattern <list|show|run> [NAME] [TASK...]",
        ));
    };
    let env = load_env()?;
    match sub {
        "list" => {
            let list: Vec<Value> = env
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
            print_json(&json!({ "ok": true, "patterns": list }));
            Ok(())
        }
        "show" => {
            let name = args
                .get(1)
                .ok_or_else(|| usage("usage: poimen pattern show <NAME>"))?;
            let Some(p) = env.config.patterns.get(name) else {
                return Err(runtime_err(
                    "unknown_pattern",
                    format!("unknown pattern {name:?}"),
                ));
            };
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
            Ok(())
        }
        "run" => run_pattern_launch(runtime_dir, &env, &args[1..]),
        other => Err(usage(format!("unknown pattern subcommand {other:?}"))),
    }
}

fn run_pattern_launch(
    runtime_dir: &Path,
    env: &LoadedEnv,
    args: &[String],
) -> Result<(), CliError> {
    let Some(name) = args.first().filter(|a| !a.starts_with('-')) else {
        return Err(usage(
            "usage: poimen pattern run <NAME> [TASK...] [--workspace <W>] [--cwd <DIR>] [--no-worktree] [--shell-fallback] [--command <CMD>] [--no-prompt-paste]",
        ));
    };
    let Some(pattern) = env.config.patterns.get(name) else {
        return Err(runtime_err(
            "unknown_pattern",
            format!("unknown pattern {name:?} (run `poimen pattern list`)"),
        ));
    };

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
                role_name: &step.role,
                explicit_name: None,
                vendor_override: None,
                model_override: None,
                workspace_override: target_ws,
                cwd_override: cwd_override.as_deref(),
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
    upsert_role_in_toml(&target_toml, &role)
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
        std::fs::write(&path, &toml_text)
            .map_err(|e| runtime_err("write_failed", e.to_string()))?;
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
    let path_raw = args
        .first()
        .ok_or_else(|| usage("usage: poimen role import <FILE> [--project|--user]"))?;
    let project_scope = args.iter().any(|a| a == "--project");
    let raw = std::fs::read_to_string(path_raw)
        .map_err(|e| runtime_err("read_failed", format!("cannot read {path_raw}: {e}")))?;
    let roles = parse_imported_roles_toml(&raw, path_raw)
        .map_err(|e| runtime_err("invalid_role_file", e))?;

    let env = load_env()?;
    let mut imported_names = Vec::new();
    let target_toml = if project_scope {
        env.cwd.join(".poimen").join("config.toml")
    } else {
        user_file(&env.config_root)
    };
    for spec in roles {
        if !env.config.vendors.contains_key(&spec.vendor) {
            return Err(runtime_err(
                "unknown_vendor",
                format!(
                    "imported role {:?} references unknown vendor {:?}",
                    spec.name, spec.vendor
                ),
            ));
        }
        if project_scope && spec.permission_ceiling > PermissionCeiling::Edit {
            return Err(runtime_err(
                "permission_escalation",
                format!(
                    "project import cannot grant permission_ceiling = \"full\" on role {:?}",
                    spec.name
                ),
            ));
        }
        upsert_role_in_toml(&target_toml, &spec)
            .map_err(|e| runtime_err("write_failed", e.to_string()))?;
        imported_names.push(spec.name);
    }
    print_json(&json!({
        "ok": true,
        "imported": imported_names,
        "path": target_toml.display().to_string(),
        "scope": if project_scope { "project" } else { "user" },
    }));
    Ok(())
}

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
        let Some(role) = env.config.roles.get(role_name) else {
            return Err(runtime_err(
                "unknown_role",
                format!(
                    "skill created at {}, but unknown role {role_name:?}",
                    path.display()
                ),
            ));
        };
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

/// Launch a role-based agent (`poimen spawn <ROLE> [TASK...]`) with vendor resolution,
/// optional isolated git worktree, private `0700`/`0600` skills bundle, and durable registration.
pub fn run_spawn(runtime_dir: &Path, args: &[String]) -> Result<(), CliError> {
    let Some(role_name) = args.first().filter(|a| !a.starts_with('-')) else {
        return Err(usage(
            "usage: poimen spawn <ROLE> [TASK...] [--name <ID>] [--vendor <V>] [--model <M>] [--workspace <W>] [--cwd <DIR>] [--no-worktree] [--shell-fallback] [--command <CMD>]",
        ));
    };

    let mut explicit_name: Option<String> = None;
    let mut vendor_override: Option<String> = None;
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

    let env = load_env()?;
    let task = task_parts.join(" ");
    let val = spawn_role_inner(
        runtime_dir,
        &env,
        SpawnRoleOpts {
            role_name,
            explicit_name: explicit_name.as_deref(),
            vendor_override: vendor_override.as_deref(),
            model_override: model_override.as_deref(),
            workspace_override,
            cwd_override: cwd_override.as_deref(),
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
    role_name: &'a str,
    explicit_name: Option<&'a str>,
    vendor_override: Option<&'a str>,
    model_override: Option<&'a str>,
    workspace_override: Option<WorkspaceId>,
    cwd_override: Option<&'a Path>,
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

    let base_cwd = opts
        .cwd_override
        .map(Path::to_path_buf)
        .unwrap_or_else(|| env.cwd.clone());
    let (effective_cwd, worktree_path, worktree_branch) = if role.worktree && !opts.no_worktree {
        match maybe_create_git_worktree(&base_cwd, &agent_name) {
            Ok(Some((wt_path, branch))) => (wt_path.clone(), Some(wt_path), Some(branch)),
            Ok(None) => (base_cwd, None, None),
            Err(e) => return Err(runtime_err("worktree_failed", e)),
        }
    } else {
        (base_cwd, None, None)
    };

    // Materialize private 0700/0600 effective skills bundle before starting the child.
    let eff_skills =
        effective_skills_for_role(role, &env.catalog, &env.config.skills, Some(&effective_cwd));
    let ts_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let bundle_dir = runtime_dir
        .join("skills")
        .join(format!("{agent_name}-{ts_ms}"));
    write_session_skills_bundle(&bundle_dir, &eff_skills)
        .map_err(|e| runtime_err("skills_bundle_failed", e.to_string()))?;

    let mut extra_env = BTreeMap::new();
    extra_env.insert("POIMEN_AGENT_NAME".into(), agent_name.clone());
    extra_env.insert("POIMEN_ROLE".into(), role.name.clone());
    extra_env.insert("POIMEN_VENDOR".into(), vendor_name.clone());
    extra_env.insert(
        "POIMEN_RESOURCE_ROLE".into(),
        role.resource_role.as_str().to_string(),
    );
    extra_env.insert(
        "POIMEN_PERMISSION_CEILING".into(),
        role.permission_ceiling.as_str().to_string(),
    );
    extra_env.insert(
        "POIMEN_READ_ONLY".into(),
        if role.read_only_default { "1" } else { "0" }.to_string(),
    );
    extra_env.insert("POIMEN_SKILLS_DIR".into(), bundle_dir.display().to_string());
    if let Some(ref mdl) = model {
        extra_env.insert("POIMEN_MODEL".into(), mdl.clone());
    }
    if let Some(ref wt) = worktree_path {
        extra_env.insert("POIMEN_WORKTREE".into(), wt.display().to_string());
    }

    // Allocate a dedicated tab in the target workspace for the spawned role agent.
    let target_tab = match client
        .call(RequestBody::CreateTab {
            workspace: target_ws,
        })
        .map_err(|e| runtime_err("daemon_error", e))?
    {
        ResponseBody::TabCreated { tab } => tab,
        ResponseBody::Error { code, message } => return Err(daemon_err(code, &message)),
        other => {
            return Err(runtime_err(
                "unexpected_response",
                format!("unexpected create_tab reply: {other:?}"),
            ));
        }
    };

    let created = match client
        .call(RequestBody::Create {
            program,
            args: prog_args,
            cwd: Some(effective_cwd.display().to_string()),
            workspace: Some(target_ws),
            tab: Some(target_tab),
            request_id: None,
            extra_env,
        })
        .map_err(|e| runtime_err("daemon_error", e))?
    {
        ResponseBody::Created { info } => info,
        ResponseBody::Error { code, message } => return Err(daemon_err(code, &message)),
        other => {
            return Err(runtime_err(
                "unexpected_response",
                format!("unexpected create reply: {other:?}"),
            ));
        }
    };
    let topo = created
        .topology
        .ok_or_else(|| runtime_err("missing_topology", "created session lacks topology"))?;

    let wt_str = worktree_path.as_ref().map(|p| p.display().to_string());
    let agent = match client
        .call(RequestBody::RegisterAgent {
            name: agent_name.clone(),
            session: created.id,
            workspace: topo.workspace,
            pane: topo.pane,
            provider: Some(vendor_name.clone()),
            role: Some(role.name.clone()),
            model: model.clone(),
            worktree_path: wt_str.clone(),
        })
        .map_err(|e| runtime_err("daemon_error", e))?
    {
        ResponseBody::AgentRegistered { agent } => agent,
        ResponseBody::Error { code, message } => return Err(daemon_err(code, &message)),
        other => {
            return Err(runtime_err(
                "unexpected_response",
                format!("unexpected register_agent reply: {other:?}"),
            ));
        }
    };

    let mut prompt_sent = false;
    if !opts.task.is_empty() && !opts.no_prompt_paste {
        thread::sleep(Duration::from_millis(80));
        let mut payload = Vec::with_capacity(opts.task.len() + 16);
        payload.extend_from_slice(b"\x1b[200~");
        payload.extend_from_slice(opts.task.as_bytes());
        payload.extend_from_slice(b"\x1b[201~\r");
        let _ = holder_write(runtime_dir, created.id, payload);
        prompt_sent = true;
    }

    let child_pid = read_meta(&session_dir(runtime_dir, created.id))
        .ok()
        .map(|m| m.child_pid);
    let skill_names: Vec<String> = eff_skills.into_iter().map(|s| s.name).collect();
    Ok(json!({
        "ok": true,
        "agent": agent.name,
        "role": role.name,
        "vendor": vendor_name,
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
        "skills": skill_names,
        "prompt_sent": prompt_sent,
    }))
}

/// If `base_cwd` is inside a git repository with a valid `HEAD`, create an isolated git worktree
/// outside the repo at `<repo_parent>/_worktrees/poimen-<agent_name>` on branch `poimen/<agent_name>`.
fn maybe_create_git_worktree(
    base_cwd: &Path,
    agent_name: &str,
) -> Result<Option<(PathBuf, String)>, String> {
    let top_out = Command::new("git")
        .arg("-C")
        .arg(base_cwd)
        .args(["rev-parse", "--show-toplevel"])
        .output();
    let Ok(top_out) = top_out else {
        return Ok(None);
    };
    if !top_out.status.success() {
        return Ok(None);
    }
    let repo_root = PathBuf::from(String::from_utf8_lossy(&top_out.stdout).trim());
    let head_ok = Command::new("git")
        .arg("-C")
        .arg(&repo_root)
        .args(["rev-parse", "--verify", "HEAD"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !head_ok {
        return Ok(None);
    }

    let parent = repo_root.parent().unwrap_or_else(|| Path::new("/tmp"));
    let wt_root = parent.join("_worktrees");
    std::fs::create_dir_all(&wt_root)
        .map_err(|e| format!("cannot create worktrees dir {}: {e}", wt_root.display()))?;

    let mut suffix = 0usize;
    let (wt_path, branch) = loop {
        let slug = if suffix == 0 {
            agent_name.to_string()
        } else {
            format!("{agent_name}-{suffix}")
        };
        let path = wt_root.join(format!("poimen-{slug}"));
        let branch = format!("poimen/{slug}");
        if !path.exists() {
            break (path, branch);
        }
        suffix += 1;
    };

    let out = Command::new("git")
        .arg("-C")
        .arg(&repo_root)
        .args(["worktree", "add", "-b", &branch])
        .arg(&wt_path)
        .arg("HEAD")
        .output()
        .map_err(|e| format!("failed to run git worktree add: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git worktree add failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(Some((wt_path, branch)))
}
