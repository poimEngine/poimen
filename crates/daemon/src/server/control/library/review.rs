use super::super::{Outcome, Session, lock};
use poimen_domain::flow::Flow;
use poimen_protocol::v2::Uuid;
use serde_json::json;
use std::path::Path;

pub(crate) struct Review {
    pub fingerprint: String,
    pub details: Vec<String>,
    pub goal: String,
    pub task: Option<Uuid>,
}

impl Session<'_> {
    #[allow(clippy::too_many_arguments)]
    pub(in crate::server::control) fn review_flow(
        &self,
        workspace: &str,
        scope: &str,
        revision: Uuid,
        cwd: &str,
        input: &str,
        goal: &str,
        task: Option<&str>,
        options: &poimen_protocol::v2::library::LaunchOptions,
        flow: &Flow,
    ) -> Outcome<Review> {
        let dir = Path::new(cwd);
        if !dir.is_absolute()
            || dir.canonicalize().as_deref().ok() != Some(dir)
            || !dir.is_dir()
            || scope
                .strip_prefix("project:")
                .is_some_and(|root| !dir.starts_with(root))
        {
            return Err("invalid_cwd");
        }
        if poimen_domain::bus::validate_request_id(input).is_err() || goal.len() > 8192 {
            return Err("invalid_request");
        }
        let (task, goal) = if let Some(task) = task {
            let (uid, text) = lock(&self.shared.store)
                .task_goal(workspace, task)
                .map_err(|_| "invalid_task")?;
            (
                Some(uid),
                if goal.trim().is_empty() {
                    text
                } else {
                    goal.to_owned()
                },
            )
        } else {
            (None, goal.to_owned())
        };
        if goal.trim().is_empty() {
            return Err("invalid_request");
        }
        let mut details = Vec::new();
        let settings = if flow.is_event_driven() || flow.version == poimen_domain::flow::VERSION_V3
        {
            let root = poimen_config::config_root(
                std::env::var_os("XDG_CONFIG_HOME").as_deref(),
                std::env::var_os("HOME").as_deref(),
            )
            .map_err(|_| "invalid_catalog")?;
            let config = poimen_config::load(
                &root,
                Some(&dir.join(".poimen/config.toml")),
                self.shared.cfg.owner_uid,
            )
            .map_err(|_| "invalid_catalog")?
            .config;
            if poimen_config::patterns::validate_flow_with_config(flow, &config)
                .iter()
                .any(|d| d.is_error())
            {
                return Err("invalid_graph");
            }
            let skills = poimen_config::load_skill_catalog(
                Some(&poimen_config::user_skills_dir(&root)),
                Some(&poimen_config::project_skills_dir(dir)),
                &config.skills,
            )
            .map_err(|_| "invalid_catalog")?;
            let mut effective = Vec::new();
            for node in &flow.nodes {
                let role = config.roles.get(&node.role).ok_or("unknown_role")?;
                let resolved = poimen_config::resolve_vendor_for_role(
                    role,
                    &config.roles,
                    &config.vendors,
                    node.vendor.as_deref(),
                    node.model.as_deref(),
                    options.command_override.is_none(),
                )
                .map_err(|_| "no_available_vendor")?;
                let account = poimen_config::accounts::resolve(
                    &root,
                    &resolved.vendor.name,
                    None,
                    Some(workspace),
                )
                .map_err(|_| "invalid_account")?;
                details.push(format!(
                    "{} · {} / {} · {} · {}",
                    node.id,
                    resolved.vendor.name,
                    resolved.model.as_deref().unwrap_or("default model"),
                    role.ceiling().as_str(),
                    role.skills.join(", ")
                ));
                effective.push(json!([node.id, format!("{resolved:?}"), account]));
            }
            format!("{config:?}:{skills:?}:{effective:?}")
        } else {
            if options != &Default::default() {
                return Err("invalid_request");
            }
            let (profile, catalog) = crate::server::patterns::catalog(self.shared, cwd, flow)?;
            crate::controllers::patterns::CompiledPattern::compile(
                flow.clone(),
                &catalog.config,
                input,
                &goal,
            )
            .map_err(|_| "invalid_graph")?;
            for node in &flow.nodes {
                let role = &catalog.config.roles[&node.role];
                let vendor = &catalog.vendors[&node.role];
                details.push(format!(
                    "{} · {} / {} · {} · {}",
                    node.id,
                    vendor.vendor.name,
                    vendor.model.as_deref().unwrap_or("default model"),
                    role.ceiling().as_str(),
                    role.skills.join(", ")
                ));
            }
            profile.fingerprint
        };
        let fingerprint = crate::controllers::patterns::result_hash(
            &json!([
                workspace, scope, revision, cwd, input, goal, task, options, settings
            ])
            .to_string(),
        );
        Ok(Review {
            fingerprint,
            details,
            goal,
            task,
        })
    }
}
