//! Resolve canvas requirements on the executing machine, before reserving any worker.
//! Only the portable Flow is imported or exported. The local plan owns its account and skill snapshots.
use crate::{
    Config, PermissionCeiling, RoleSpec, SkillDoc, VendorSpec,
    accounts::{self, Account},
};
use poimen_domain::flow::{Diagnostic, Flow, Node};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
};

pub(crate) fn native_backend(provider: &str) -> Option<&'static str> {
    match provider {
        "codex" => Some("codex-acp"),
        "claude" => Some("claude-api-acp"),
        _ => None,
    }
}

/// User-owned grants, scoped to both the workspace and its canonical project directory.
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct MachineBindings {
    #[serde(default)]
    pub workspace: BTreeMap<String, WorkspaceGrant>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceGrant {
    pub cwd: PathBuf,
    pub ceiling: String,
    /// A node can select a different local account than its workspace preference.
    #[serde(default)]
    pub accounts: BTreeMap<String, String>,
    /// These nodes wait for an explicit scoped execution grant on another device.
    #[serde(default)]
    pub remote_nodes: std::collections::BTreeSet<String>,
    /// Optional friendly names, scoped to a provider. Targets must still exist in its native catalog.
    #[serde(default)]
    pub model_aliases: BTreeMap<String, BTreeMap<String, String>>,
}

impl MachineBindings {
    pub fn load(root: &Path) -> Result<Self, String> {
        let file = root.join("poimen/canvas-bindings.toml");
        match crate::load::read_limited(&file, 1024 * 1024, Some(crate::load::euid())) {
            Ok(text) => toml::from_str(&text)
                .map_err(|e| format!("Invalid canvas-bindings.toml at {:?}", e.span())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(format!("Cannot read local canvas bindings: {e}")),
        }
    }
}

/// Only for the local preflight response and private run audit.
#[derive(Serialize, Debug)]
pub struct BindingReview {
    pub role: String,
    pub role_sha256: String,
    pub skills: BTreeMap<String, String>,
    pub provider: String,
    pub model: String,
    pub account_id: String,
    pub billing: accounts::Access,
    pub ceiling: String,
    pub tool_scope: String,
    pub inputs: Vec<String>,
    pub persona: Option<String>,
    pub worktree: bool,
}

pub struct NodeBinding {
    pub review: BindingReview,
    pub role: RoleSpec,
    pub vendor: VendorSpec,
    pub account: Account,
    pub skills: Vec<SkillDoc>,
}

pub struct BindingContext<'a> {
    pub config: &'a Config,
    pub workspace: &'a str,
    pub cwd: &'a Path,
    pub machine: &'a MachineBindings,
    pub accounts: &'a [Account],
    pub skills: &'a BTreeMap<String, SkillDoc>,
}

pub fn skill_diagnostics(
    flow: &Flow,
    config: &Config,
    skills: &BTreeMap<String, SkillDoc>,
) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    for (i, node) in flow.nodes.iter().enumerate() {
        let (Some(req), Some(role)) = (&node.requires, config.roles.get(&node.role)) else {
            continue;
        };
        let required: std::collections::BTreeSet<_> = req
            .skills
            .iter()
            .chain(&role.skills)
            .map(String::as_str)
            .chain(std::iter::once("poimen-events"))
            .collect();
        for name in required {
            if skills.get(name).is_none_or(|doc| doc.is_disabled) {
                diagnostics.push(Diagnostic::error(
                    format!("nodes[{i}].requires.skills"),
                    "missing_skill",
                    format!("{}: install or enable skill {name}", node.id),
                ));
            }
        }
    }
    diagnostics
}

impl BindingContext<'_> {
    pub fn resolve(
        &self,
        flow: &Flow,
        models: impl FnMut(&Account) -> Result<Vec<String>, String>,
    ) -> Result<BTreeMap<String, NodeBinding>, Vec<Diagnostic>> {
        self.resolve_local(flow, &std::collections::BTreeSet::new(), models)
    }

    pub fn resolve_local(
        &self,
        flow: &Flow,
        remote: &std::collections::BTreeSet<String>,
        mut models: impl FnMut(&Account) -> Result<Vec<String>, String>,
    ) -> Result<BTreeMap<String, NodeBinding>, Vec<Diagnostic>> {
        let mut errors = crate::patterns::validate_flow_with_config(flow, self.config);
        errors.extend(skill_diagnostics(flow, self.config, self.skills));
        errors.retain(Diagnostic::is_error);
        if !errors.is_empty() {
            return Err(errors);
        }
        let mut plan = BTreeMap::new();
        for (i, node) in flow.nodes.iter().enumerate() {
            if remote.contains(&node.id) {
                continue;
            }
            match self.bind(flow, node, &mut models) {
                Ok(binding) => {
                    plan.insert(node.id.clone(), binding);
                }
                Err((field, code, message)) => errors.push(Diagnostic::error(
                    format!("nodes[{i}].{field}"),
                    code,
                    format!("{}: {message}", node.id),
                )),
            }
        }
        if errors.is_empty() {
            Ok(plan)
        } else {
            Err(errors)
        }
    }

    fn bind(
        &self,
        flow: &Flow,
        node: &Node,
        models: &mut impl FnMut(&Account) -> Result<Vec<String>, String>,
    ) -> Result<NodeBinding, (&'static str, &'static str, String)> {
        let req = node.requires.as_ref().ok_or((
            "requires",
            "unbound_node",
            "Enable local binding for every agent in this team".into(),
        ))?;
        let mut role = self.config.roles.get(&node.role).cloned().ok_or((
            "role",
            "unknown_role",
            "Install the required role".into(),
        ))?;
        let provider = node.vendor.as_deref().unwrap_or(&role.vendor);
        let vendor = self
            .config
            .vendors
            .get(provider)
            .filter(|v| !v.disabled)
            .ok_or((
                "vendor",
                "unknown_vendor",
                format!("Enable provider {provider}"),
            ))?;
        let native = flow.version == poimen_domain::flow::VERSION_V3;
        let backend = native_backend(provider);
        let native_vendor = backend
            .and_then(|b| self.config.vendors.get(b))
            .filter(|v| !v.disabled);
        let execution_vendor = if native {
            native_vendor
                .filter(|v| v.adapter() == poimen_providers::Adapter::Acp)
                .ok_or((
                    "vendor",
                    "unsupported_binding_adapter",
                    "Configure the native ACP adapter".into(),
                ))?
        } else {
            vendor
        };
        let adapter_ceiling = if native {
            execution_vendor.acp_modes.keys().max().copied().ok_or((
                "vendor",
                "unsupported_binding_adapter",
                "Configure explicit native permission modes".into(),
            ))?
        } else {
            match (provider, vendor.command.as_str()) {
                ("claude", "claude") => PermissionCeiling::Deny,
                ("codex", "codex") => PermissionCeiling::Edit,
                _ => {
                    return Err((
                        "vendor",
                        "unsupported_binding_adapter",
                        "Choose a terminal adapter with enforced tool scopes".into(),
                    ));
                }
            }
        };
        if !native
            && (!vendor.args.is_empty()
                || vendor.acp_mode.is_some()
                || vendor.model_flag.as_deref() != Some("--model"))
        {
            return Err((
                "vendor",
                "unsupported_binding_adapter",
                "Restore the standard terminal arguments and --model selector".into(),
            ));
        }
        if execution_vendor
            .adapter()
            .require(&role.required_capabilities)
            .is_err()
        {
            return Err((
                "role",
                "missing_capability",
                "Select an adapter supporting all role capabilities".into(),
            ));
        }
        let grant = self
            .machine
            .workspace
            .get(self.workspace)
            .filter(|g| g.cwd == self.cwd)
            .ok_or((
                "requires",
                "host_unauthorized",
                "Authorize this workspace and project directory in local canvas-bindings.toml"
                    .into(),
            ))?;
        let workspace_ceiling = PermissionCeiling::parse_str(&grant.ceiling).ok_or((
            "requires",
            "invalid_grant",
            "Set a valid workspace ceiling on this host".into(),
        ))?;
        let selected = grant.accounts.get(&node.id).map(String::as_str);
        let account = accounts::pick(self.accounts, provider, selected, Some(self.workspace))
            .map_err(|why| {
                (
                    "vendor",
                    why,
                    format!("Select an active local {provider} account for this node"),
                )
            })?
            .ok_or((
                "vendor",
                "account_required",
                format!("Link a local {provider} account and select it for this workspace"),
            ))?;
        let profile = account.profile.as_deref().ok_or((
            "vendor",
            "account_unisolated",
            "Select an account with an isolated provider profile".into(),
        ))?;
        let mut account = account.clone();
        account.profile = Some(accounts::check_profile(profile).map_err(|_| {
            (
                "vendor",
                "account_unisolated",
                "Repair the selected account profile directory".to_owned(),
            )
        })?);
        if let Some(billing) = req.billing.as_deref()
            && accounts::Access::parse(billing) != Some(account.access)
        {
            return Err((
                "requires.billing",
                "billing_mismatch",
                format!("Select a {provider} account with {billing} billing"),
            ));
        }
        if !native && account.access == accounts::Access::Cloud {
            return Err(("requires.billing", "unsupported_binding_billing",
                "The terminal launcher cannot pin a cloud deployment. Select an explicitly authorized API profile and review the plan".into()));
        }
        let requested = node
            .model
            .as_deref()
            .or(role.model.as_deref())
            .or(vendor.default_model.as_deref())
            .ok_or((
                "model",
                "model_required",
                "Select a model from this account's catalog".into(),
            ))?;
        let catalog = models(&account).map_err(|why| ("model", "catalog_unavailable", why))?;
        let model = catalog.iter().find(|id| *id == requested).or_else(|| {
            let target = grant.model_aliases.get(provider)?.get(requested)?;
            catalog.iter().find(|id| *id == target)
        }).ok_or(("model", "model_unavailable",
            format!("Select an ID from this {provider} account's model catalog or map {requested:?} to a listed ID in model_aliases")))?;
        let exported = crate::export_role_toml(&role).map_err(|e| ("role", "invalid_role", e))?;
        for skill in req
            .skills
            .iter()
            .map(String::as_str)
            .chain(std::iter::once("poimen-events"))
        {
            if !role.skills.iter().any(|s| s == skill) {
                role.skills.push(skill.to_owned());
            }
        }
        let node_ceiling = node
            .max_permission_ceiling
            .as_deref()
            .and_then(PermissionCeiling::parse_str)
            .unwrap_or(PermissionCeiling::Full);
        let mut ceiling = role
            .ceiling()
            .min(node_ceiling)
            .min(workspace_ceiling)
            .min(self.config.threads.permission_ceiling)
            .min(adapter_ceiling);
        // Unattended agents cannot satisfy an interactive tool approval.
        if !native && ceiling == PermissionCeiling::Ask {
            ceiling = PermissionCeiling::Deny;
        }
        if native && execution_vendor.mode(Some(ceiling), ceiling).is_err() {
            return Err((
                "max_permission_ceiling",
                "unsupported_native_mode",
                format!(
                    "Configure an ACP mode for the approved {} ceiling",
                    ceiling.as_str()
                ),
            ));
        }
        role.permission_ceiling = ceiling;
        role.read_only_default = ceiling == PermissionCeiling::Deny;
        role.can_spawn = false;
        let skills = crate::effective_skills_for_role(
            &role,
            self.skills,
            &self.config.skills,
            Some(self.cwd),
        );
        let mut inputs = vec!["Task goal and linked task details; node persona, role and selected skill instructions; workspace files available to the adapter".into()];
        for source in &flow.nodes {
            for topic in source
                .publishes
                .iter()
                .filter(|t| node.consumes.contains(t))
            {
                let sender = source
                    .vendor
                    .as_deref()
                    .or_else(|| {
                        self.config
                            .roles
                            .get(&source.role)
                            .map(|r| r.vendor.as_str())
                    })
                    .unwrap_or("unresolved");
                inputs.push(format!("{} ({sender}) -> {} ({provider}): topic {topic} messages and artifact references", source.id,node.id));
            }
        }
        let review = BindingReview {
            role: role.name.clone(),
            role_sha256: format!("{:x}", Sha256::digest(exported)),
            skills: skills
                .iter()
                .map(|s| {
                    (
                        s.name.clone(),
                        format!("{:x}", Sha256::digest(s.to_markdown())),
                    )
                })
                .collect(),
            provider: provider.to_owned(),
            model: model.clone(),
            account_id: account.id.clone(),
            billing: account.access,
            ceiling: ceiling.as_str().into(),
            tool_scope: if native {
                format!(
                    "Native {} chat, operator-approved {} mode",
                    backend.unwrap_or("unknown"),
                    ceiling.as_str()
                )
            } else {
                match (provider, ceiling) {
                    ("claude", _) => {
                        "Read, Glob and Grep within the project and assigned skill bundle"
                    }
                    ("codex", PermissionCeiling::Edit) => {
                        "Codex workspace-write sandbox, network disabled"
                    }
                    _ => "Codex read-only sandbox, network disabled",
                }
                .into()
            },
            inputs,
            persona: node.persona.clone(),
            worktree: role.worktree,
        };
        Ok(NodeBinding {
            review,
            role,
            vendor: vendor.clone(),
            account,
            skills,
        })
    }
}
