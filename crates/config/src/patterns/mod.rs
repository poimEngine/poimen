//! Standalone typed flow documents, ceiling checks, and proposal validation.
//! Existing `[patterns]` templates keep their ordered launch semantics.
use crate::load::read_limited;
use crate::{Config, PermissionCeiling};
use poimen_domain::{
    bus::Requirement,
    flow::{Flow, MAX_DOCUMENT_BYTES},
};
use std::collections::BTreeMap;
use std::path::Path;

pub fn parse_json(bytes: &[u8]) -> Result<Flow, String> {
    Flow::from_json(bytes)
}

pub fn parse_toml(source: &str) -> Result<Flow, String> {
    if source.len() > MAX_DOCUMENT_BYTES {
        return Err("flow exceeds 1 MiB".into());
    }
    let flow: Flow = toml::from_str(source).map_err(|e| e.message().to_string())?;
    flow.validate()?;
    Ok(flow)
}

pub fn load(path: &Path) -> Result<Flow, String> {
    let source = read_limited(path, MAX_DOCUMENT_BYTES as u64, None)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    match path.extension().and_then(|ext| ext.to_str()) {
        Some("json") => parse_json(source.as_bytes()),
        Some("toml") => parse_toml(&source),
        _ => Err("expected a .json or .toml flow".into()),
    }
}

/// Validate a typed flow against the resolved role catalog and an authorized permission ceiling.
///
/// Rejects unknown roles, unsupported output formats, any node whose role exceeds `max_ceiling`
/// or its own `max_permission_ceiling`, and any role with `can_spawn = true` when `!allow_spawn`.
pub fn validate_against_ceiling(
    flow: &Flow,
    config: &Config,
    max_ceiling: PermissionCeiling,
    allow_spawn: bool,
) -> Result<(), String> {
    flow.validate()?;
    for node in &flow.nodes {
        let role = config
            .roles
            .get(&node.role)
            .ok_or_else(|| format!("unknown role '{}' on node '{}'", node.role, node.id))?;
        if !(Requirement {
            format: &node.output,
            input_revision: "preview",
        })
        .valid()
        {
            return Err(format!(
                "unsupported evidence format '{}' on node '{}'",
                node.output, node.id
            ));
        }
        let effective = role.ceiling();
        if effective > max_ceiling {
            return Err(format!(
                "node '{}' requests role '{}' with permission ceiling '{}' exceeding authorized ceiling '{}'",
                node.id,
                role.name,
                effective.as_str(),
                max_ceiling.as_str()
            ));
        }
        if !allow_spawn && role.can_spawn {
            return Err(format!(
                "node '{}' requests role '{}' with can_spawn=true, exceeding authorized permissions",
                node.id, role.name
            ));
        }
        if let Some(declared) = node.max_permission_ceiling.as_deref() {
            let declared_ceiling = PermissionCeiling::parse_str(declared).ok_or_else(|| {
                format!(
                    "invalid max_permission_ceiling {:?} on node '{}'",
                    declared, node.id
                )
            })?;
            if declared_ceiling > max_ceiling {
                return Err(format!(
                    "node '{}' declares max_permission_ceiling '{}' exceeding authorized ceiling '{}'",
                    node.id,
                    declared_ceiling.as_str(),
                    max_ceiling.as_str()
                ));
            }
            if effective > declared_ceiling {
                return Err(format!(
                    "node '{}' assigns role '{}' ({}) exceeding its max_permission_ceiling '{}'",
                    node.id,
                    role.name,
                    effective.as_str(),
                    declared_ceiling.as_str()
                ));
            }
        }
    }
    Ok(())
}

/// Validate a generated or derived flow proposal against an optional baseline template and ceiling.
///
/// Rejects any generated plan that widens `permission_ceiling` or enables `can_spawn` relative to
/// the baseline template (overall or per matching node ID) or relative to `max_ceiling`.
pub fn validate_generated_proposal(
    proposal: &Flow,
    baseline: Option<&Flow>,
    config: &Config,
    max_ceiling: PermissionCeiling,
    allow_spawn: bool,
) -> Result<(), String> {
    validate_against_ceiling(proposal, config, max_ceiling, allow_spawn)?;
    let Some(base) = baseline else {
        return Ok(());
    };
    base.validate()?;
    let mut base_max = PermissionCeiling::Deny;
    let mut base_allows_spawn = false;
    let mut base_nodes = BTreeMap::new();
    for node in &base.nodes {
        let role = config.roles.get(&node.role).ok_or_else(|| {
            format!(
                "baseline node '{}' references unknown role '{}'",
                node.id, node.role
            )
        })?;
        let ceiling = role.ceiling();
        if ceiling > base_max {
            base_max = ceiling;
        }
        if role.can_spawn {
            base_allows_spawn = true;
        }
        base_nodes.insert(node.id.as_str(), (ceiling, role.can_spawn));
    }
    for node in &proposal.nodes {
        let role = &config.roles[&node.role];
        let ceiling = role.ceiling();
        if ceiling > base_max {
            return Err(format!(
                "generated plan node '{}' requests permission ceiling '{}' exceeding baseline ceiling '{}'",
                node.id,
                ceiling.as_str(),
                base_max.as_str()
            ));
        }
        if role.can_spawn && !base_allows_spawn {
            return Err(format!(
                "generated plan node '{}' requests can_spawn=true not permitted by baseline",
                node.id
            ));
        }
        if let Some(&(orig_ceiling, orig_spawn)) = base_nodes.get(node.id.as_str()) {
            if ceiling > orig_ceiling {
                return Err(format!(
                    "generated plan node '{}' widens permission ceiling from '{}' to '{}'",
                    node.id,
                    orig_ceiling.as_str(),
                    ceiling.as_str()
                ));
            }
            if role.can_spawn && !orig_spawn {
                return Err(format!(
                    "generated plan node '{}' widens can_spawn from false to true",
                    node.id
                ));
            }
        }
    }
    Ok(())
}
