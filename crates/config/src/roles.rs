//! Built-in and user/project-configured agent Vendors and Roles (Shepherd-inspired, integrated with Poimen `lowmem`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

/// How a vendor CLI receives skills prepared by Poimen for a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VendorSkillsMode {
    /// Vendor supports native skills directories (e.g. Claude).
    Native,
    /// Vendor reads developer/system instruction files (e.g. Codex).
    Instructions,
    /// Skills are delivered via an initial prompt or `POIMEN_SKILLS_DIR` (e.g. Gemini/agy or custom CLIs).
    #[default]
    Prompt,
}

impl VendorSkillsMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::Instructions => "instructions",
            Self::Prompt => "prompt",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s {
            "native" => Some(Self::Native),
            "instructions" => Some(Self::Instructions),
            "prompt" => Some(Self::Prompt),
            _ => None,
        }
    }
}

/// Resource priority tier mirroring `poimen_sdk::policy::ResourceRole` so `poimen-lowmem` protects
/// lead roles (such as `brain` / `architect`) automatically.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RoleResourceTier {
    Lead,
    Active,
    #[default]
    Worker,
    Idle,
}

impl RoleResourceTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lead => "lead",
            Self::Active => "active",
            Self::Worker => "worker",
            Self::Idle => "idle",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s {
            "lead" => Some(Self::Lead),
            "active" => Some(Self::Active),
            "worker" => Some(Self::Worker),
            "idle" => Some(Self::Idle),
            _ => None,
        }
    }
}

/// Definition of an agent CLI vendor (built-in or user-defined).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VendorSpec {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    pub default_model: Option<String>,
    pub model_flag: Option<String>,
    pub skills_mode: VendorSkillsMode,
    /// Its permission mode, for an agent that speaks ACP instead of using a terminal.
    pub acp_mode: Option<String>,
    /// What the agent calls each level. A level that is not here is not offered.
    pub acp_modes: BTreeMap<PermissionCeiling, String>,
    pub disabled: bool,
    pub builtin: bool,
}

impl VendorSpec {
    pub fn available(&self) -> bool {
        !self.disabled
            && (self.adapter() == poimen_providers::Adapter::Simulator
                || is_command_on_path(&self.command))
    }

    /// The mode for a conversation, as the agent calls it, and its level if the
    /// user gave it one. Without `chosen` it is `acp_mode`. It never goes over
    /// `ceiling`, and a level that the agent lacks is not replaced by another.
    pub fn mode(
        &self,
        chosen: Option<PermissionCeiling>,
        ceiling: PermissionCeiling,
    ) -> Result<(Option<PermissionCeiling>, &str), &'static str> {
        let default = self.acp_mode.as_deref().ok_or("not_structured")?;
        let known = self.acp_modes.iter().find(|(_, mode)| *mode == default);
        let Some(level) = chosen.or(known.map(|(level, _)| *level)) else {
            // Nobody said how much this mode allows.
            return match ceiling {
                PermissionCeiling::Full => Ok((None, default)),
                _ => Err("mode_unclassified"),
            };
        };
        let level = level.min(ceiling);
        let mode = self.acp_modes.get(&level).ok_or("mode_unavailable")?;
        Ok((Some(level), mode))
    }

    pub fn adapter(&self) -> poimen_providers::Adapter {
        use poimen_providers::Adapter;
        if self.acp_mode.is_some() {
            return Adapter::Acp;
        }
        let cmd_name = std::path::Path::new(&self.command)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(self.command.as_str());
        match (self.name.as_str(), cmd_name) {
            ("simulator", "poimen") => Adapter::Simulator,
            ("claude", "claude") => Adapter::Claude,
            _ => Adapter::Generic,
        }
    }
}

/// Maximum tool/write privilege allowed for a role (`11 §7` safety ceiling; project config may only tighten).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum PermissionCeiling {
    Deny = 0,
    Ask = 1,
    #[default]
    Edit = 2,
    Full = 3,
}

impl PermissionCeiling {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Deny => "deny",
            Self::Ask => "ask",
            Self::Edit => "edit",
            Self::Full => "full",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s {
            "deny" => Some(Self::Deny),
            "ask" => Some(Self::Ask),
            "edit" => Some(Self::Edit),
            "full" => Some(Self::Full),
            _ => None,
        }
    }
}

/// Definition of an agent role (built-in or user/project custom).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleSpec {
    pub name: String,
    pub vendor: String,
    pub model: Option<String>,
    pub fallback: Vec<String>,
    pub must_differ_from: Option<String>,
    pub worktree: bool,
    pub can_spawn: bool,
    pub resource_role: RoleResourceTier,
    pub permission_ceiling: PermissionCeiling,
    pub read_only_default: bool,
    pub required_capabilities: Vec<poimen_providers::Capability>,
    pub skills: Vec<String>,
    pub prompt: Option<String>,
    pub builtin: bool,
}

impl RoleSpec {
    /// The most that a conversation with this role can do.
    pub fn ceiling(&self) -> PermissionCeiling {
        match self.read_only_default {
            true => PermissionCeiling::Deny,
            false => self.permission_ceiling,
        }
    }
}

/// Built-in agent CLI vendors shipped out of the box.
pub fn builtin_vendors() -> BTreeMap<String, VendorSpec> {
    let mut map = BTreeMap::new();
    for v in [
        VendorSpec {
            name: "simulator".into(),
            command: "poimen".into(),
            args: Vec::new(),
            default_model: None,
            model_flag: None,
            skills_mode: VendorSkillsMode::Instructions,
            acp_mode: None,
            acp_modes: BTreeMap::new(),
            disabled: false,
            builtin: true,
        },
        VendorSpec {
            name: "claude".into(),
            command: "claude".into(),
            args: Vec::new(),
            default_model: Some("sonnet".into()),
            model_flag: Some("--model".into()),
            skills_mode: VendorSkillsMode::Native,
            acp_mode: None,
            acp_modes: BTreeMap::new(),
            disabled: false,
            builtin: true,
        },
        VendorSpec {
            name: "codex".into(),
            command: "codex".into(),
            args: Vec::new(),
            default_model: None,
            model_flag: Some("--model".into()),
            skills_mode: VendorSkillsMode::Instructions,
            acp_mode: None,
            acp_modes: BTreeMap::new(),
            disabled: false,
            builtin: true,
        },
        VendorSpec {
            name: "gemini".into(),
            command: "agy".into(),
            args: Vec::new(),
            default_model: None,
            model_flag: Some("--model".into()),
            skills_mode: VendorSkillsMode::Prompt,
            acp_mode: None,
            acp_modes: BTreeMap::new(),
            disabled: false,
            builtin: true,
        },
    ] {
        map.insert(v.name.clone(), v);
    }
    // The ACP adapters that `:chat` and `poimen thread` talk to, with the modes
    // that `tests/fixtures/real-agents/certify.py` checks.
    for (name, command, default, modes) in [
        (
            "claude-acp",
            "claude-agent-acp",
            "default",
            &[
                (PermissionCeiling::Deny, "plan"),
                (PermissionCeiling::Ask, "default"),
                (PermissionCeiling::Edit, "acceptEdits"),
                (PermissionCeiling::Full, "bypassPermissions"),
            ][..],
        ),
        (
            "codex-acp",
            "codex-acp",
            "read-only",
            &[
                (PermissionCeiling::Ask, "read-only"),
                (PermissionCeiling::Edit, "workspace-write"),
                (PermissionCeiling::Full, "agent-full-access"),
            ][..],
        ),
    ] {
        map.insert(
            name.into(),
            VendorSpec {
                name: name.into(),
                command: command.into(),
                args: Vec::new(),
                default_model: None,
                model_flag: None,
                skills_mode: VendorSkillsMode::Instructions,
                acp_mode: Some(default.into()),
                acp_modes: modes.iter().map(|(l, m)| (*l, m.to_string())).collect(),
                disabled: false,
                builtin: true,
            },
        );
    }
    if let Some(mut api) = map.get("claude-acp").cloned() {
        api.name = "claude-api-acp".into();
        api.args.push("--hide-claude-auth".into());
        map.insert(api.name.clone(), api);
    }
    map
}

/// Built-in agent roles shipped out of the box (`brain`, `coder`, `reviewer`, `auditor`,
/// `tester`, `researcher`, `docs`, `architect`) aligned with `poimen-context` `11 §7`.
pub fn builtin_roles() -> BTreeMap<String, RoleSpec> {
    let s = |list: &[&str]| list.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
    let mut map = BTreeMap::new();
    for r in [
        RoleSpec {
            name: "brain".into(),
            vendor: "claude".into(),
            model: Some("opus".into()),
            fallback: s(&["codex", "gemini"]),
            must_differ_from: None,
            worktree: false,
            can_spawn: true,
            resource_role: RoleResourceTier::Lead,
            permission_ceiling: PermissionCeiling::Full,
            read_only_default: false,
            required_capabilities: Vec::new(),
            skills: s(&[
                "plan-tasks",
                "poimen-orchestrate",
                "poimen-bus",
                "poimen-control",
                "poimen-events",
            ]),
            prompt: Some(
                "Plan work, split independent subtasks with clear acceptance criteria, coordinate workers over the Poimen bus, and aggregate verified outcomes."
                    .into(),
            ),
            builtin: true,
        },
        RoleSpec {
            name: "coder".into(),
            vendor: "codex".into(),
            model: None,
            fallback: s(&["claude", "gemini"]),
            must_differ_from: None,
            worktree: true,
            can_spawn: false,
            resource_role: RoleResourceTier::Active,
            permission_ceiling: PermissionCeiling::Edit,
            read_only_default: false,
            required_capabilities: Vec::new(),
            skills: s(&[
                "implement-task",
                "write-tests",
                "conventional-commits",
                "poimen-events",
            ]),
            prompt: Some(
                "Implement focused, well-tested changes inside your isolated worktree and verify all relevant checks before reporting completion."
                    .into(),
            ),
            builtin: true,
        },
        RoleSpec {
            name: "reviewer".into(),
            vendor: "gemini".into(),
            model: None,
            fallback: s(&["claude", "codex"]),
            must_differ_from: Some("coder".into()),
            worktree: false,
            can_spawn: false,
            resource_role: RoleResourceTier::Worker,
            permission_ceiling: PermissionCeiling::Ask,
            read_only_default: true,
            required_capabilities: Vec::new(),
            skills: s(&["code-review", "security-review", "poimen-events"]),
            prompt: Some(
                "Perform an independent correctness, regression, and security review. Report concrete defects with file/line evidence before approving."
                    .into(),
            ),
            builtin: true,
        },
        RoleSpec {
            name: "auditor".into(),
            vendor: "claude".into(),
            model: Some("opus".into()),
            fallback: s(&["gemini", "codex"]),
            must_differ_from: Some("coder".into()),
            worktree: false,
            can_spawn: false,
            resource_role: RoleResourceTier::Worker,
            permission_ceiling: PermissionCeiling::Ask,
            read_only_default: true,
            required_capabilities: Vec::new(),
            skills: s(&["security-review", "code-review"]),
            prompt: Some(
                "Audit security boundaries, permissions, secrets handling, and supply-chain invariants in read-only mode without modifying repository files."
                    .into(),
            ),
            builtin: true,
        },
        RoleSpec {
            name: "tester".into(),
            vendor: "claude".into(),
            model: Some("sonnet".into()),
            fallback: s(&["codex", "gemini"]),
            must_differ_from: None,
            worktree: false,
            can_spawn: false,
            resource_role: RoleResourceTier::Worker,
            permission_ceiling: PermissionCeiling::Edit,
            read_only_default: false,
            required_capabilities: Vec::new(),
            skills: s(&["write-tests", "debug", "poimen-events"]),
            prompt: Some(
                "Design edge-case and regression tests, reproduce failures deterministically, isolate root causes, and verify fixes with real test runs."
                    .into(),
            ),
            builtin: true,
        },
        RoleSpec {
            name: "researcher".into(),
            vendor: "gemini".into(),
            model: None,
            fallback: s(&["claude", "codex"]),
            must_differ_from: None,
            worktree: false,
            can_spawn: false,
            resource_role: RoleResourceTier::Worker,
            permission_ceiling: PermissionCeiling::Ask,
            read_only_default: true,
            required_capabilities: Vec::new(),
            skills: s(&["docs-lookup", "plan-tasks", "poimen-events"]),
            prompt: Some(
                "Survey codebases, protocols, and documentation in read-only mode and return concise, evidence-backed findings with exact file references."
                    .into(),
            ),
            builtin: true,
        },
        RoleSpec {
            name: "docs".into(),
            vendor: "gemini".into(),
            model: None,
            fallback: s(&["claude", "codex"]),
            must_differ_from: None,
            worktree: false,
            can_spawn: false,
            resource_role: RoleResourceTier::Worker,
            permission_ceiling: PermissionCeiling::Edit,
            read_only_default: false,
            required_capabilities: Vec::new(),
            skills: s(&["docs-lookup", "manual-sync", "poimen-events"]),
            prompt: Some(
                "Keep user manuals, architecture notes, and examples accurate and verified against the current code and CLI flags."
                    .into(),
            ),
            builtin: true,
        },
        RoleSpec {
            name: "architect".into(),
            vendor: "claude".into(),
            model: Some("opus".into()),
            fallback: s(&["gemini", "codex"]),
            must_differ_from: None,
            worktree: false,
            can_spawn: false,
            resource_role: RoleResourceTier::Lead,
            permission_ceiling: PermissionCeiling::Ask,
            read_only_default: true,
            required_capabilities: Vec::new(),
            skills: s(&["plan-tasks", "security-review", "docs-lookup", "poimen-events"]),
            prompt: Some(
                "Evaluate architectural boundaries, protocol stability, dependency edges, and trade-offs; produce concise ADRs and design specs."
                    .into(),
            ),
            builtin: true,
        },
    ] {
        map.insert(r.name.clone(), r);
    }
    map
}

/// Check whether `command` is executable on the current `$PATH` (or as an explicit path).
pub fn is_command_on_path(command: &str) -> bool {
    if command.is_empty() || command.contains('\0') {
        return false;
    }
    let path = Path::new(command);
    if command.contains('/') {
        return is_executable_file(path);
    }
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&path_var) {
        if is_executable_file(&dir.join(command)) {
            return true;
        }
    }
    false
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    meta.is_file() && (meta.permissions().mode() & 0o111 != 0)
}

/// Resolution outcome for picking a vendor/model for `role`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedVendor {
    pub vendor: VendorSpec,
    pub model: Option<String>,
    pub used_fallback: bool,
    pub cross_review_note: Option<String>,
}

/// Resolve which vendor and model should execute `role`, honoring explicit overrides, `disabled`,
/// `$PATH` availability (when `check_path` is true), `fallback`, and `must_differ_from`.
pub fn resolve_vendor_for_role(
    role: &RoleSpec,
    roles: &BTreeMap<String, RoleSpec>,
    vendors: &BTreeMap<String, VendorSpec>,
    override_vendor: Option<&str>,
    override_model: Option<&str>,
    check_path: bool,
) -> Result<ResolvedVendor, String> {
    resolve_vendor_for_role_with_capabilities(
        role,
        roles,
        vendors,
        override_vendor,
        override_model,
        check_path,
        &[],
    )
}

/// Resolve the vendor for `role` requiring every adapter capability in `required`.
pub fn resolve_vendor_for_role_with_capabilities(
    role: &RoleSpec,
    roles: &BTreeMap<String, RoleSpec>,
    vendors: &BTreeMap<String, VendorSpec>,
    override_vendor: Option<&str>,
    override_model: Option<&str>,
    check_path: bool,
    required: &[poimen_providers::Capability],
) -> Result<ResolvedVendor, String> {
    let is_usable = |v: &VendorSpec| -> bool {
        let present = if check_path {
            v.available()
        } else {
            !v.disabled
        };
        present && v.adapter().require(required).is_ok()
    };

    if let Some(ov) = override_vendor {
        let Some(v) = vendors.get(ov) else {
            return Err(format!("unknown vendor {ov:?}"));
        };
        if !is_usable(v) {
            return Err(format!(
                "requested vendor {ov:?} (command {:?}) is disabled or not installed on PATH",
                v.command
            ));
        }
        let model = override_model
            .map(str::to_owned)
            .or_else(|| role.model.clone())
            .or_else(|| v.default_model.clone());
        return Ok(ResolvedVendor {
            vendor: v.clone(),
            model,
            used_fallback: false,
            cross_review_note: None,
        });
    }

    // Determine vendor to avoid for cross-review (`must_differ_from`), if any.
    let avoid_vendor: Option<String> = role
        .must_differ_from
        .as_deref()
        .and_then(|other_name| roles.get(other_name))
        .and_then(|other_role| {
            let mut chain = vec![other_role.vendor.as_str()];
            chain.extend(other_role.fallback.iter().map(String::as_str));
            chain.into_iter().find_map(|vn| {
                vendors
                    .get(vn)
                    .filter(|v| is_usable(v))
                    .map(|v| v.name.clone())
            })
        });

    let mut candidates: Vec<&str> = Vec::with_capacity(1 + role.fallback.len());
    candidates.push(role.vendor.as_str());
    for fb in &role.fallback {
        if !candidates.contains(&fb.as_str()) {
            candidates.push(fb.as_str());
        }
    }

    // First pass: find a usable candidate that also satisfies `must_differ_from`.
    for (idx, cand) in candidates.iter().enumerate() {
        let Some(v) = vendors.get(*cand) else {
            continue;
        };
        if !is_usable(v) {
            continue;
        }
        if avoid_vendor.as_deref() == Some(v.name.as_str()) {
            continue;
        }
        let model = override_model
            .map(str::to_owned)
            .or_else(|| if idx == 0 { role.model.clone() } else { None })
            .or_else(|| v.default_model.clone());
        return Ok(ResolvedVendor {
            vendor: v.clone(),
            model,
            used_fallback: idx > 0,
            cross_review_note: None,
        });
    }

    // Second pass: if `must_differ_from` eliminated the only installed vendor, allow it with an honest note.
    for (idx, cand) in candidates.iter().enumerate() {
        let Some(v) = vendors.get(*cand) else {
            continue;
        };
        if !is_usable(v) {
            continue;
        }
        let model = override_model
            .map(str::to_owned)
            .or_else(|| if idx == 0 { role.model.clone() } else { None })
            .or_else(|| v.default_model.clone());
        let note = role.must_differ_from.as_ref().map(|other| {
            format!(
                "only one usable vendor ({}) is installed; could not differ from role {other:?}",
                v.name
            )
        });
        return Ok(ResolvedVendor {
            vendor: v.clone(),
            model,
            used_fallback: idx > 0,
            cross_review_note: note,
        });
    }

    Err(format!(
        "no usable vendor installed for role {:?} (tried: {})",
        role.name,
        candidates.join(", ")
    ))
}

/// Validate cross-references across `roles`, `vendors`, and known `skill_names`.
pub fn validate_roles_and_vendors(
    roles: &BTreeMap<String, RoleSpec>,
    vendors: &BTreeMap<String, VendorSpec>,
    known_skills: &BTreeSet<String>,
) -> Result<(), String> {
    for (name, role) in roles {
        if !vendors.contains_key(&role.vendor) {
            return Err(format!(
                "role {name:?} references unknown vendor {:?}",
                role.vendor
            ));
        }
        for fb in &role.fallback {
            if !vendors.contains_key(fb) {
                return Err(format!(
                    "role {name:?} references unknown fallback vendor {fb:?}"
                ));
            }
        }
        if let Some(ref other) = role.must_differ_from {
            if other == name {
                return Err(format!(
                    "role {name:?} cannot set must_differ_from to itself"
                ));
            }
            if !roles.contains_key(other) {
                return Err(format!(
                    "role {name:?} sets must_differ_from={other:?}, which does not exist"
                ));
            }
        }
        for sk in &role.skills {
            if !known_skills.contains(sk) {
                return Err(format!("role {name:?} references unknown skill {sk:?}"));
            }
        }
    }
    Ok(())
}

/// Read or initialize a TOML document at `path` (ensuring `schema_version = 1`).
pub(crate) fn load_or_init_toml_table(path: &Path) -> io::Result<toml::Table> {
    if path.exists() {
        let raw = crate::load::read_limited(path, 65536, Some(crate::load::euid()))?;
        let parsed: toml::Table = toml::from_str(&raw)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        Ok(parsed)
    } else {
        let mut root = toml::Table::new();
        root.insert("schema_version".into(), toml::Value::Integer(1));
        Ok(root)
    }
}

/// Atomically persist `table` to `path` with private `0700` parent dir and `0600` file permissions.
pub(crate) fn save_toml_table_private(path: &Path, table: &toml::Table) -> io::Result<()> {
    let rendered = toml::to_string_pretty(table)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    crate::load::write_private(path, rendered.as_bytes(), true)
}

/// Create or update `[roles.<name>]` in `config.toml` (`0600`) without disturbing other sections.
pub fn upsert_role_in_toml(path: &Path, role: &RoleSpec) -> io::Result<()> {
    let mut root = load_or_init_toml_table(path)?;
    insert_role(&mut root, role)?;
    save_toml_table_private(path, &root)
}

/// Check the entire candidate document before publishing any imported project role.
pub fn upsert_project_roles(user_root: &Path, path: &Path, roles: &[RoleSpec]) -> io::Result<()> {
    let mut root = load_or_init_toml_table(path)?;
    for role in roles {
        insert_role(&mut root, role)?;
    }
    let text = toml::to_string_pretty(&root).map_err(io::Error::other)?;
    crate::load::resolve_project(
        user_root,
        crate::load::euid(),
        Some((&text, &path.display().to_string())),
    )
    .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    crate::load::write_private(path, text.as_bytes(), true)
}

fn roles_table(root: &mut toml::Table) -> io::Result<&mut toml::Table> {
    root.entry("roles".to_string())
        .or_insert_with(|| toml::Value::Table(toml::Table::new()))
        .as_table_mut()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "[roles] must be a table"))
}

fn insert_role(root: &mut toml::Table, role: &RoleSpec) -> io::Result<()> {
    let roles_tbl = roles_table(root)?;
    let mut entry = toml::Table::new();
    entry.insert("vendor".into(), toml::Value::String(role.vendor.clone()));
    if let Some(ref model) = role.model {
        entry.insert("model".into(), toml::Value::String(model.clone()));
    }
    if !role.fallback.is_empty() {
        entry.insert(
            "fallback".into(),
            toml::Value::Array(
                role.fallback
                    .iter()
                    .map(|s| toml::Value::String(s.clone()))
                    .collect(),
            ),
        );
    }
    if let Some(ref mdf) = role.must_differ_from {
        entry.insert("must_differ_from".into(), toml::Value::String(mdf.clone()));
    }
    entry.insert("worktree".into(), toml::Value::Boolean(role.worktree));
    entry.insert("can_spawn".into(), toml::Value::Boolean(role.can_spawn));
    entry.insert(
        "resource_role".into(),
        toml::Value::String(role.resource_role.as_str().to_string()),
    );
    entry.insert(
        "permission_ceiling".into(),
        toml::Value::String(role.permission_ceiling.as_str().to_string()),
    );
    entry.insert(
        "read_only_default".into(),
        toml::Value::Boolean(role.read_only_default),
    );
    entry.insert(
        "skills".into(),
        toml::Value::Array(
            role.skills
                .iter()
                .map(|s| toml::Value::String(s.clone()))
                .collect(),
        ),
    );
    if !role.required_capabilities.is_empty() {
        entry.insert(
            "required_capabilities".into(),
            toml::Value::try_from(&role.required_capabilities)
                .expect("capability names serialize to strings"),
        );
    }
    if let Some(ref prompt) = role.prompt {
        entry.insert("prompt".into(), toml::Value::String(prompt.clone()));
    }
    roles_tbl.insert(role.name.clone(), toml::Value::Table(entry));
    Ok(())
}

/// Remove `[roles.<name>]` from `config.toml`. Returns `true` if removed.
pub fn delete_role_in_toml(path: &Path, name: &str) -> io::Result<bool> {
    if !path.exists() {
        return Ok(false);
    }
    let mut root = load_or_init_toml_table(path)?;
    let removed = root
        .get_mut("roles")
        .and_then(toml::Value::as_table_mut)
        .and_then(|t| t.remove(name))
        .is_some();
    if removed {
        save_toml_table_private(path, &root)?;
    }
    Ok(removed)
}

/// Add or remove one skill on `[roles.<role_name>].skills` in `config.toml` (seeding from `effective_role` if not yet written).
pub fn mutate_role_skill_in_toml(
    path: &Path,
    effective_role: &RoleSpec,
    skill: &str,
    add: bool,
) -> io::Result<Vec<String>> {
    let mut skills = effective_role.skills.clone();
    if add {
        if !skills.iter().any(|s| s == skill) {
            skills.push(skill.to_string());
        }
    } else {
        skills.retain(|s| s != skill);
    }
    // A project edit must not persist inherited instructions or vendor settings.
    let mut root = load_or_init_toml_table(path)?;
    let entry = roles_table(&mut root)?
        .entry(effective_role.name.clone())
        .or_insert_with(|| toml::Value::Table(toml::Table::new()))
        .as_table_mut()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "role must be a table"))?;
    entry.insert(
        "skills".into(),
        toml::Value::try_from(&skills).map_err(io::Error::other)?,
    );
    save_toml_table_private(path, &root)?;
    Ok(skills)
}

/// Serialize one role as a portable TOML document (`schema_version = 1`, `[roles.<name>]`)
/// suitable for `poimen role export` / `poimen role import` (`07.17c`).
pub fn export_role_toml(role: &RoleSpec) -> Result<String, String> {
    let mut root = toml::Table::new();
    root.insert("schema_version".into(), toml::Value::Integer(1));
    insert_role(&mut root, role).map_err(|e| e.to_string())?;
    toml::to_string_pretty(&root).map_err(|e| e.to_string())
}

/// Parse an exported roles TOML file (`schema_version = 1`, `[roles.<name>]`) and return
/// only the roles explicitly defined inside that document.
pub fn parse_imported_roles_toml(raw: &str, file: &str) -> Result<Vec<RoleSpec>, String> {
    let parsed = crate::Config::parse(raw, file).map_err(|e| e.to_string())?;
    let tbl: toml::Table = toml::from_str(raw).map_err(|e| e.to_string())?;
    let Some(roles_tbl) = tbl.get("roles").and_then(toml::Value::as_table) else {
        return Err("imported file does not contain a [roles.<name>] table".to_string());
    };
    let builtins = builtin_roles();
    let mut out = Vec::new();
    for name in roles_tbl.keys() {
        if let Some(role) = parsed.roles.get(name) {
            let mut spec = role.clone();
            spec.builtin = builtins.contains_key(name);
            out.push(spec);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_adapter_recognizes_absolute_binary_paths() {
        let mut vendors = builtin_vendors();
        let claude = vendors.get_mut("claude").unwrap();
        claude.command = "/usr/local/bin/claude".into();
        assert_eq!(claude.adapter(), poimen_providers::Adapter::Claude);
    }

    #[test]
    fn capability_filtered_resolution_falls_back_to_instruction_capable_vendor() {
        let roles = builtin_roles();
        let vendors = builtin_vendors();
        let coder = &roles["coder"];
        let resolved = resolve_vendor_for_role_with_capabilities(
            coder,
            &roles,
            &vendors,
            None,
            None,
            false,
            &[poimen_providers::Capability::Instructions],
        )
        .unwrap();
        assert_eq!(resolved.vendor.name, "claude");
        assert!(resolved.used_fallback);
    }
}
