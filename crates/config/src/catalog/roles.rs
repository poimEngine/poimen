use super::{Catalog, Proposal, error, precedence, source};
use crate::{
    Config, PermissionCeiling, RoleResourceTier, RoleSpec, load::MAX_FILE_BYTES, resolve_with_lua,
    validate_roles_and_vendors,
};
use std::collections::BTreeSet;

pub(super) fn summary(role: &RoleSpec) -> String {
    let model = role.model.as_deref().unwrap_or("default");
    let fallback = if role.fallback.is_empty() {
        "none".to_string()
    } else {
        role.fallback.join(", ")
    };
    let differ = role.must_differ_from.as_deref().unwrap_or("none");
    let caps = if role.required_capabilities.is_empty() {
        "none".to_string()
    } else {
        role.required_capabilities
            .iter()
            .map(|c| format!("{c:?}").to_lowercase())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let prompt = if role.prompt.as_deref().is_some_and(|p| !p.trim().is_empty()) {
        "set"
    } else {
        "none"
    };
    format!(
        "{}  model={model}  {}  spawn={}  read-only={}  worktree={}\n  priority={}  fallback={fallback}  must-differ={differ}\n  capabilities={caps}  prompt={prompt}  skills={}",
        role.vendor,
        role.permission_ceiling.as_str(),
        role.can_spawn,
        role.read_only_default,
        role.worktree,
        role.resource_role.as_str(),
        role.skills.join(", ")
    )
}

/// Apply this check to both the unmasked user definitions and the actual
/// project result. An override must not hide a grant that activates elsewhere.
fn guard(before: Option<&RoleSpec>, next: &RoleSpec) -> Result<(), String> {
    let elevated = next.permission_ceiling
        > before.map_or(PermissionCeiling::Edit, |r| r.permission_ceiling)
        || (next.can_spawn && !before.is_some_and(|r| r.can_spawn))
        || (next.resource_role == RoleResourceTier::Lead
            && !before.is_some_and(|r| r.resource_role == RoleResourceTier::Lead))
        || before.is_some_and(|r| {
            (r.read_only_default && !next.read_only_default)
                || (r.worktree && !next.worktree)
                || (r.must_differ_from.is_some() && r.must_differ_from != next.must_differ_from)
                || r.required_capabilities
                    .iter()
                    .any(|c| !next.required_capabilities.contains(c))
        });
    if elevated {
        return Err(format!(
            "roles.{}.permissions cannot be widened by import",
            next.name
        ));
    }
    Ok(())
}

impl Catalog<'_> {
    pub(super) fn role(&self, name: &str) -> Result<&RoleSpec, String> {
        self.cfg
            .roles
            .get(name)
            .ok_or_else(|| format!("unknown role {name}"))
    }

    pub(super) fn role_layers(
        &self,
    ) -> Result<std::collections::BTreeMap<String, Vec<&'static str>>, String> {
        let mut layers = std::collections::BTreeMap::<String, Vec<_>>::new();
        for (src, tier) in [
            (&self.repo, "project"),
            (&self.lua, "user Lua"),
            (&self.user, "user"),
        ] {
            if let Some((text, file)) = source(src) {
                let partial = if tier == "user Lua" {
                    crate::lua::eval_lua(text, file)
                } else {
                    crate::schema::Partial::parse(text, file)
                }
                .map_err(error)?;
                for name in partial.roles.into_keys() {
                    layers.entry(name).or_default().push(tier);
                }
            }
        }
        for name in crate::builtin_roles().into_keys() {
            layers.entry(name).or_default().push("built-in");
        }
        Ok(layers)
    }

    pub(super) fn role_edit(&self, raw: &str) -> Result<Proposal, String> {
        let incoming: toml::Table = toml::from_str(raw).map_err(error)?;
        if incoming
            .keys()
            .any(|k| k != "schema_version" && k != "roles")
        {
            return Err("only schema_version and roles may be imported".into());
        }
        let partial = crate::schema::Partial::parse(raw, "role import").map_err(error)?;
        let names: Vec<_> = partial.roles.into_keys().collect();
        if names.is_empty() {
            return Err("no roles in import".into());
        }
        let path = self.base().join("config.toml");
        let target = if self.project { &self.repo } else { &self.user };
        let mut table: toml::Table =
            toml::from_str(source(target).map_or("schema_version = 1", |s| s.0)).map_err(error)?;
        let roles = table
            .entry("roles")
            .or_insert_with(|| toml::Value::Table(toml::Table::new()))
            .as_table_mut()
            .ok_or("expected roles table")?;
        let mut replaced_in_file = Vec::new();
        for name in &names {
            crate::validate_slug(name)?;
            if roles.contains_key(name) {
                replaced_in_file.push(name.clone());
            }
            roles.insert(name.clone(), incoming["roles"][name].clone());
        }
        let content = toml::to_string_pretty(&table).map_err(error)?;
        if content.len() as u64 > MAX_FILE_BYTES {
            return Err("resulting configuration exceeds 64 KiB".into());
        }
        let candidate = Some((content.as_str(), "catalog proposal"));
        let lua = source(&self.lua);
        let user = source(&self.user);
        let next = if self.project {
            resolve_with_lua(user, lua, candidate)
        } else {
            resolve_with_lua(candidate, lua, source(&self.repo))
        }
        .map_err(error)?
        .config;
        let check = |old: &Config, new: &Config, skills: BTreeSet<String>| -> Result<(), String> {
            for n in &names {
                let role = new
                    .roles
                    .get(n)
                    .ok_or_else(|| format!("invalid role {n}"))?;
                guard(old.roles.get(n), role)?;
            }
            validate_roles_and_vendors(&new.roles, &new.vendors, &skills)
        };
        check(&self.cfg, &next, self.skills.keys().cloned().collect())?;
        if !self.project {
            let skills = crate::load_skill_catalog(
                Some(&crate::user_skills_dir(self.root)),
                None,
                &next.skills,
            )?;
            for layer in std::iter::once(None).chain(lua.map(Some)) {
                let old = resolve_with_lua(user, layer, None).map_err(error)?.config;
                let new = resolve_with_lua(candidate, layer, None)
                    .map_err(error)?
                    .config;
                check(&old, &new, skills.keys().cloned().collect())?;
            }
        }
        let mut lines = vec!["Roles merge by field across layers".into()];
        if !replaced_in_file.is_empty() {
            lines.push(format!(
                "Note: replaces existing [roles.<name>] table in target {} config: {}",
                self.scope(),
                replaced_in_file.join(", ")
            ));
        }
        let mut repeats = false;
        let mut existing = self.role_layers()?;
        for n in &names {
            let layers = existing.remove(n).unwrap_or_default();
            repeats |= !layers.is_empty();
            lines.push(precedence(n, &layers, self.scope()));
            lines.push(summary(&next.roles[n]));
        }
        Ok(Proposal {
            names,
            repeats,
            path,
            content,
            lines,
        })
    }
}
