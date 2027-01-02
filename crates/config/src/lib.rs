//! Versioned TOML configuration and safe resolution of user and project settings.

pub mod accounts;
pub mod catalog;
mod flow;
pub mod limits;
mod load;
mod lua;
pub mod machines_patterns;
pub mod mesh;
pub mod patterns;
pub mod plugins;
pub mod policy;
mod resolve;
pub mod roles;
mod schema;
pub mod skills;
pub mod tui_prefs;
pub use flow::FlowLimits;
pub mod worktree;

pub use catalog::builtin_typed_templates;
pub use limits::{HistoryRetention, MAX_HISTORY_BYTES, PasteDecision, TerminalLimits, explain_key};
pub use load::{
    Current, config_root, enter_safe_mode, load, safe_mode, user_file, user_lua_file,
    write_default_user_config, write_default_user_lua,
};
pub use lua::{default_lua_template, restricted_lua};
pub use machines_patterns::{
    MachinePresence, MachineRole, MachineSpec, PatternSpec, PatternStep, builtin_patterns,
    is_private_vpn_ip, probe_machine_presence, render_pattern_ascii_tree,
    validate_private_wireguard_address,
};
pub use poimen_domain::validation::{ValidationLimits, ValidationMode};
pub use policy::{
    AutonomyOutcome, AutonomyPolicy, AutonomyRequest, MAX_POLICY_CONCURRENT,
    MAX_POLICY_DURATION_SECS, PolicyPreview, PolicyViolation, PressurePolicy, evaluate_autonomy,
};
pub use resolve::{Resolved, Source, resolve, resolve_with_lua};
pub use roles::{
    PermissionCeiling, ResolvedVendor, RoleResourceTier, RoleSpec, VendorSkillsMode, VendorSpec,
    builtin_roles, builtin_vendors, delete_role_in_toml, export_role_toml, is_command_on_path,
    mutate_role_skill_in_toml, parse_imported_roles_toml, resolve_vendor_for_role,
    resolve_vendor_for_role_with_capabilities, upsert_project_roles, upsert_role_in_toml,
    validate_roles_and_vendors,
};
pub use schema::{
    Agents, BorderStyle, ColorDepth, Config, ConfigError, KeymapConfig, KeymapProfile,
    LayoutPreset, Mesh, RgbColor, SCHEMA_VERSION, Session, ShellProfile, Terminal, ThemeConfig,
    ThemePreset, TuiConfig, default_template,
};
pub use skills::{
    SkillDoc, SkillTier, SkillsConfig, builtin_skills, create_skill_file,
    detect_repo_language_skills, effective_skills_for_role, load_skill_catalog,
    mutate_skills_list_in_toml, parse_skill_md, project_skills_dir, reset_or_delete_skill_dir,
    save_skill_markdown, user_skills_dir, validate_slug, write_session_skills_bundle,
};
pub use tui_prefs::{UserPrefEdit, edit_user_prefs};
pub use worktree::{
    DEFAULT_WORKTREE_TIMEOUT_SECS, MAX_WORKTREE_SCRIPT_ARGS, MAX_WORKTREE_TIMEOUT_SECS,
    WorktreeConfig, WorktreeScript, WorktreeScriptKind,
};
