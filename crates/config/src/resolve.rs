//! Merge built-in defaults, the user file and the project file, and record where each key came from.

use crate::lua::eval_lua;
use crate::schema::{Config, ConfigError, Partial};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    Default,
    /// The user file, by the name given to `resolve`.
    User(String),
    Project(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub config: Config,
    /// Winning source per key. `shell_profiles` is tracked as one key.
    pub sources: BTreeMap<&'static str, Source>,
}

const KEYS: [&str; 30] = [
    "validation",
    "session.default_shell_profile",
    "session.max_concurrent",
    "agents.default_provider",
    "terminal.scrollback_lines",
    "terminal.history_bytes",
    "terminal.max_paste_bytes",
    "terminal.confirm_multiline_paste",
    "shell_profiles",
    "tui",
    "theme",
    "keymap",
    "vendors",
    "roles",
    "skills",
    "mesh",
    "threads.quota_mib",
    "threads.permission_ceiling",
    "plugins",
    "autonomy",
    "worktree",
    "flow.demand_driven",
    "flow.max_ready",
    "flow.max_concurrent",
    "flow.topic_ttl_secs",
    "flow.max_attempts",
    "flow.max_turns",
    "flow.stream_buffer_bytes",
    "flow.artifact_quota_bytes",
    "flow.retention_days",
];

fn set_keys(p: &Partial) -> Vec<&'static str> {
    let flags = [
        p.validation.is_some(),
        p.default_shell_profile.is_some(),
        p.max_concurrent.is_some(),
        p.default_provider.is_some(),
        p.scrollback_lines.is_some(),
        p.history_bytes.is_some(),
        p.max_paste_bytes.is_some(),
        p.confirm_multiline_paste.is_some(),
        !p.shell_profiles.is_empty(),
        p.tui.is_set(),
        p.theme.is_set(),
        p.keymap.is_set(),
        !p.vendors.is_empty(),
        !p.roles.is_empty(),
        p.skills.is_set(),
        p.mesh.is_set(),
        p.threads_quota_mib.is_some(),
        p.threads_ceiling.is_some(),
        !p.plugins.is_empty(),
        !p.autonomy.is_empty(),
        p.worktree.is_set(),
        p.flow.demand_driven.is_some(),
        p.flow.max_ready.is_some(),
        p.flow.max_concurrent.is_some(),
        p.flow.topic_ttl_secs.is_some(),
        p.flow.max_attempts.is_some(),
        p.flow.max_turns.is_some(),
        p.flow.stream_buffer_bytes.is_some(),
        p.flow.artifact_quota_bytes.is_some(),
        p.flow.retention_days.is_some(),
    ];
    KEYS.iter()
        .zip(flags)
        .filter(|(_, set)| *set)
        .map(|(k, _)| *k)
        .collect()
}

fn describe(s: &Source) -> String {
    match s {
        Source::Default => "the built-in default".into(),
        Source::User(f) | Source::Project(f) => f.clone(),
    }
}

/// Each argument is `(document text, file name for diagnostics)`.
///
/// The user file may set everything, including shell profiles (executables are trusted at user scope only).
/// A project file may select a default profile or provider and may lower a numeric limit, never raise it,
/// and it cannot define shell profiles.
pub fn resolve(
    user: Option<(&str, &str)>,
    project: Option<(&str, &str)>,
) -> Result<Resolved, ConfigError> {
    resolve_with_lua(user, None, project)
}

/// Resolve defaults, user TOML, optional user Lua (`init.lua`), and optional project TOML.
///
/// Project files never execute Lua and may only tighten limits or select approved profiles/providers.
pub fn resolve_with_lua(
    user: Option<(&str, &str)>,
    user_lua: Option<(&str, &str)>,
    project: Option<(&str, &str)>,
) -> Result<Resolved, ConfigError> {
    let mut config = Config::default();
    let mut sources: BTreeMap<&'static str, Source> =
        KEYS.iter().map(|k| (*k, Source::Default)).collect();

    if let Some((text, file)) = user {
        let p = Partial::parse(text, file)?;
        for k in set_keys(&p) {
            sources.insert(k, Source::User(file.to_owned()));
        }
        config = p.apply(config);
    }

    if let Some((text, file)) = user_lua {
        let p = eval_lua(text, file)?;
        p.check_validation(Some(config.validation), file)?;
        for k in set_keys(&p) {
            sources.insert(k, Source::User(file.to_owned()));
        }
        config = p.apply(config);
    }

    if let Some((text, file)) = project {
        let mut p = Partial::parse(text, file)?;
        let err = |key: &str, message: String| ConfigError {
            file: file.to_owned(),
            key: Some(key.to_owned()),
            message,
        };
        if p.validation.is_some() {
            return Err(err(
                "validation",
                "validation limits are shared across projects and set at user scope".into(),
            ));
        }
        if p.skills.global.is_some() {
            return Err(err(
                "skills.global",
                "global skills are configured by the user only".into(),
            ));
        }
        if let Some(disabled) = p.skills.disabled.as_mut() {
            for name in &config.skills.disabled {
                if !disabled.contains(name) {
                    disabled.push(name.clone());
                }
            }
        }
        if !config.skills.auto_detect_language && p.skills.auto_detect_language == Some(true) {
            return Err(err(
                "skills.auto_detect_language",
                "a project cannot enable automatic skills disabled by the user".into(),
            ));
        }
        if !p.shell_profiles.is_empty() {
            return Err(err("shell_profiles", "project files cannot define shell profiles; executables are trusted at user scope only".into()));
        }
        if !p.vendors.is_empty() {
            return Err(err(
                "vendors",
                "project files cannot define vendors; executables are trusted at user scope only"
                    .into(),
            ));
        }
        if !p.machines.is_empty() {
            return Err(err(
                "machines",
                "project files cannot define remote machines; WireGuard hosts are trusted at user scope only"
                    .into(),
            ));
        }
        if p.mesh.is_set() {
            return Err(err(
                "mesh",
                "project files cannot configure the network link; it is trusted at user scope only"
                    .into(),
            ));
        }
        if p.threads_quota_mib.is_some() {
            return Err(err(
                "threads.quota_mib",
                "project files cannot set the quota of conversations; it is user scope only".into(),
            ));
        }
        if p.threads_ceiling.is_some() {
            return Err(err(
                "threads.permission_ceiling",
                "project files cannot set the limit of conversations; tighten the ceiling of a role"
                    .into(),
            ));
        }
        if !p.plugins.is_empty() {
            return Err(err(
                "plugins",
                "project files cannot configure plugins; they are trusted at user scope only"
                    .into(),
            ));
        }
        if !p.autonomy.is_empty() {
            return Err(err(
                "autonomy",
                "project files cannot configure autonomy policies; they are trusted at user scope only"
                    .into(),
            ));
        }
        if p.tui.is_set() {
            return Err(err(
                "tui",
                "project files cannot override TUI layout; UI preferences are user scope only"
                    .into(),
            ));
        }
        if p.theme.is_set() {
            return Err(err(
                "theme",
                "project files cannot override theme; UI preferences are user scope only".into(),
            ));
        }
        if p.keymap.is_set() {
            return Err(err(
                "keymap",
                "project files cannot override keymaps; keybindings are user scope only".into(),
            ));
        }
        p.flow
            .validate(Some(&config.flow))
            .map_err(|(key, message)| err(key, message))?;
        let limits = [
            (
                "session.max_concurrent",
                p.max_concurrent,
                config.session.max_concurrent,
            ),
            (
                "terminal.scrollback_lines",
                p.scrollback_lines,
                config.terminal.scrollback_lines,
            ),
            (
                "terminal.max_paste_bytes",
                p.max_paste_bytes,
                config.terminal.max_paste_bytes,
            ),
        ];
        for (key, wanted, current) in limits {
            if let Some(v) = wanted
                && v > current
            {
                return Err(err(
                    key,
                    format!(
                        "{v} exceeds the limit {current} set by {}",
                        describe(&sources[key])
                    ),
                ));
            }
        }
        if let (Some(wanted), Some(current)) = (p.history_bytes, config.terminal.history_bytes)
            && wanted > current
        {
            return Err(err(
                "terminal.history_bytes",
                format!(
                    "{wanted} exceeds the limit {current} set by {}",
                    describe(&sources["terminal.history_bytes"])
                ),
            ));
        }
        if p.confirm_multiline_paste == Some(false) && config.terminal.confirm_multiline_paste {
            return Err(err(
                "terminal.confirm_multiline_paste",
                "project files cannot disable multiline paste confirmation".into(),
            ));
        }
        // Project files may declare worktree scripts (subject to explicit operator approval before
        // execution) and may lower timeout_secs, never raise it above the effective user limit.
        if let Some(wanted) = p.worktree.timeout_secs
            && wanted > config.worktree.timeout_secs
        {
            return Err(err(
                "worktree.timeout_secs",
                format!(
                    "{wanted} exceeds the limit {} set by {}",
                    config.worktree.timeout_secs,
                    describe(&sources["worktree"])
                ),
            ));
        }
        for (kind, script) in [
            ("setup", p.worktree.setup.as_ref()),
            ("run", p.worktree.run.as_ref()),
            ("cleanup", p.worktree.cleanup.as_ref()),
        ] {
            if let Some(secs) = script.and_then(|s| s.timeout_secs)
                && secs > config.worktree.timeout_secs
            {
                return Err(err(
                    &format!("worktree.{kind}.timeout_secs"),
                    format!(
                        "{secs} exceeds the limit {} set by {}",
                        config.worktree.timeout_secs,
                        describe(&sources["worktree"])
                    ),
                ));
            }
        }
        for name in p.patterns.keys() {
            if config.patterns.contains_key(name) {
                return Err(err(
                    &format!("patterns.{name}"),
                    "project patterns must use a new name".into(),
                ));
            }
        }
        // Contract 11 §7 safety: project files may restrict role permissions, never widen them.
        for (role_name, pr) in &p.roles {
            let previous = config.roles.get(role_name);
            if pr.can_spawn == Some(true) && !previous.is_some_and(|r| r.can_spawn) {
                return Err(err(
                    &format!("roles.{role_name}.can_spawn"),
                    "only user settings may grant permission to spawn other roles".into(),
                ));
            }
            if pr.resource_role == Some(crate::RoleResourceTier::Lead)
                && !previous.is_some_and(|r| r.resource_role == crate::RoleResourceTier::Lead)
            {
                return Err(err(
                    &format!("roles.{role_name}.resource_role"),
                    "only user settings may assign lead priority".into(),
                ));
            }
            if let Some(existing) = config.roles.get(role_name) {
                if existing.worktree && pr.worktree == Some(false) {
                    return Err(err(
                        &format!("roles.{role_name}.worktree"),
                        "project files cannot disable an existing worktree requirement".into(),
                    ));
                }
                if pr.prompt.is_some() && pr.prompt != existing.prompt {
                    return Err(err(
                        &format!("roles.{role_name}.prompt"),
                        "set instructions for an existing role in user settings".into(),
                    ));
                }
                if existing.must_differ_from.is_some()
                    && pr.must_differ_from.is_some()
                    && pr.must_differ_from != existing.must_differ_from
                {
                    return Err(err(
                        &format!("roles.{role_name}.must_differ_from"),
                        "project files cannot change the existing review target".into(),
                    ));
                }
                if let Some(req) = &pr.required_capabilities
                    && existing
                        .required_capabilities
                        .iter()
                        .any(|c| !req.contains(c))
                {
                    return Err(err(
                        &format!("roles.{role_name}.required_capabilities"),
                        "project files cannot remove required capabilities".into(),
                    ));
                }
                if let Some(wanted) = pr.permission_ceiling
                    && wanted > existing.permission_ceiling
                {
                    return Err(err(
                        &format!("roles.{role_name}.permission_ceiling"),
                        format!(
                            "project files cannot widen permission_ceiling from {:?} to {:?}",
                            existing.permission_ceiling.as_str(),
                            wanted.as_str()
                        ),
                    ));
                }
                if pr.read_only_default == Some(false) && existing.read_only_default {
                    return Err(err(
                        &format!("roles.{role_name}.read_only_default"),
                        "project files cannot disable read_only_default on a read-only role".into(),
                    ));
                }
            } else if let Some(wanted) = pr.permission_ceiling
                && wanted > crate::roles::PermissionCeiling::Edit
            {
                return Err(err(
                    &format!("roles.{role_name}.permission_ceiling"),
                    "project-defined roles cannot grant permission_ceiling = \"full\"".into(),
                ));
            }
        }
        for k in set_keys(&p) {
            sources.insert(k, Source::Project(file.to_owned()));
        }
        config = p.apply(config);
    }

    let blame = match &sources["session.default_shell_profile"] {
        Source::Default => "built-in defaults".to_owned(),
        Source::User(f) | Source::Project(f) => f.clone(),
    };
    config.check_default_profile(&blame)?;
    let keymap_blame = match &sources["keymap"] {
        Source::Default => "built-in defaults".to_owned(),
        Source::User(f) | Source::Project(f) => f.clone(),
    };
    config.keymap.validate(&keymap_blame)?;
    Ok(Resolved { config, sources })
}
