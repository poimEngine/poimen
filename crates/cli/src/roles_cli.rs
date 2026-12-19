//! Scriptable JSON CLI for `poimen vendor`, `poimen role`, and `poimen skill` (#120).

use crate::json_cli::CliError;
use poimen_config::{
    Config, RoleResourceTier, RoleSpec, SkillDoc, config_root, create_skill_file,
    delete_role_in_toml, effective_skills_for_role, is_command_on_path, load as load_config,
    load_skill_catalog, mutate_role_skill_in_toml, mutate_skills_list_in_toml, project_skills_dir,
    reset_or_delete_skill_dir, resolve_vendor_for_role, upsert_role_in_toml, user_file,
    user_skills_dir, validate_roles_and_vendors, validate_slug,
};
use poimen_daemon::current_uid;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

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
        p_skills.is_dir().then_some(p_skills.as_path()),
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

pub fn run_role(args: &[String]) -> Result<(), CliError> {
    let Some(sub) = args.first().map(String::as_str) else {
        return Err(usage(
            "usage: poimen role <list|show|create|add-skill|remove-skill|delete> ...",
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
