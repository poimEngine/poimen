//! Machine-local preflight used for both review and the confirmed start.
use super::{Outcome, invalid};
use poimen_config::{
    Config, PermissionCeiling, accounts,
    bindings::{BindingContext, MachineBindings, NodeBinding},
};
use poimen_domain::flow::Flow;
use poimen_protocol::v2::native::{Billing, ChatFeature};
use poimen_sdk::ControlClient;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    path::Path,
    time::{Duration, Instant},
};

#[derive(Default)]
pub(super) struct Team {
    local: BTreeMap<String, NodeBinding>,
    pub deferred: BTreeMap<String, Value>,
}

impl Team {
    pub fn get(&self, id: &str) -> Option<&NodeBinding> {
        self.local.get(id)
    }
}

/// Resolve every node with account metadata and model listing before reserving a worker.
pub(super) fn preflight(
    runtime: &Path,
    config: &Config,
    flow: &Flow,
    root: &Path,
    cwd: &Path,
    workspace: &str,
) -> Outcome<Team> {
    let machine = MachineBindings::load(root).map_err(invalid)?;
    let grant = machine.workspace.get(workspace).filter(|g| g.cwd == cwd);
    let mut pending = std::collections::BTreeSet::new();
    let mut deferred = BTreeMap::new();
    for node in &flow.nodes {
        if !grant.is_some_and(|g| g.remote_nodes.contains(&node.id)) {
            continue;
        }
        if flow.version != poimen_domain::flow::VERSION_V3 {
            return Err(invalid("Remote node grants require a relationship flow"));
        }
        let role = config
            .roles
            .get(&node.role)
            .ok_or_else(|| invalid("Install the reviewed node role"))?;
        let provider = node.vendor.as_ref().ok_or_else(|| {
            invalid(format!(
                "{}: select an explicit destination provider",
                node.id
            ))
        })?;
        let model = node.model.as_ref().ok_or_else(|| {
            invalid(format!(
                "{}: select an explicit destination model ID",
                node.id
            ))
        })?;
        let ceiling = grant
            .and_then(|g| PermissionCeiling::parse_str(&g.ceiling))
            .ok_or_else(|| invalid("Invalid workspace ceiling"))?
            .min(config.threads.permission_ceiling)
            .min(role.ceiling())
            .min(
                node.max_permission_ceiling
                    .as_deref()
                    .and_then(PermissionCeiling::parse_str)
                    .unwrap_or(PermissionCeiling::Full),
            );
        let required = node
            .requires
            .as_ref()
            .ok_or_else(|| invalid("Remote nodes require explicit binding requirements"))?;
        pending.insert(node.id.clone());
        deferred.insert(node.id.clone(),json!({"placement":"awaiting_remote_approval","provider":provider,
            "model":model,"role":node.role,"ceiling":ceiling.as_str(),"billing":required.billing,
            "skills":required.skills,"capabilities":required.capabilities,"account_id":null,"inputs":[]}));
    }
    let accounts = accounts::load_accounts(&accounts::accounts_file(root)).map_err(invalid)?;
    let skills = poimen_config::load_skill_catalog(
        Some(&poimen_config::user_skills_dir(root)),
        Some(&poimen_config::project_skills_dir(cwd)),
        &config.skills,
    )
    .map_err(invalid)?;
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut client =
        ControlClient::connect_until(&crate::socket_path(runtime), deadline).map_err(invalid)?;
    // A catalog belongs to one selected account. Reuse it only within this preflight.
    let mut catalogs: BTreeMap<String, Result<Vec<String>, String>> = BTreeMap::new();
    let mut team = BindingContext {
        config,
        workspace,
        cwd,
        machine: &machine,
        accounts: &accounts,
        skills: &skills,
    }
    .resolve_local(flow, &pending, |account| {
        catalogs
            .entry(account.id.clone())
            .or_insert_with(|| native_models(&mut client, account, deadline))
            .clone()
    })
    .map_err(|diags| {
        invalid(
            diags
                .iter()
                .map(|d| format!("{} [{}] {}", d.path, d.code, d.message))
                .collect::<Vec<_>>()
                .join("\n"),
        )
    })?;
    if accounts::load_accounts(&accounts::accounts_file(root)).map_err(invalid)? != accounts {
        return Err(invalid(
            "Local accounts changed during discovery. Review the current plan again",
        ));
    }
    for (id, binding) in &team {
        let adapter = if flow.version == poimen_domain::flow::VERSION_V3 {
            let backend = match binding.review.provider.as_str() {
                "claude" => "claude-api-acp",
                "codex" => "codex-acp",
                _ => return Err(invalid(format!("{id}: unknown native adapter"))),
            };
            config
                .vendors
                .get(backend)
                .ok_or_else(|| invalid(format!("{id}: configure adapter {backend}")))?
        } else {
            &binding.vendor
        };
        if !adapter.available() {
            return Err(invalid(format!(
                "{id}: install the {} adapter on this host",
                adapter.name
            )));
        }
    }
    if flow.version == poimen_domain::flow::VERSION_V3 {
        for route in super::relations::routes(flow.compile_relationships().map_err(invalid)?) {
            let id = &route.source.node;
            let provider = team
                .get(id)
                .map(|b| b.review.provider.as_str())
                .or_else(|| deferred.get(id).and_then(|d| d["provider"].as_str()))
                .ok_or_else(|| invalid("Missing route producer"))?
                .to_owned();
            let target = team
                .get(&route.destination)
                .map(|b| b.review.provider.as_str())
                .or_else(|| {
                    deferred
                        .get(&route.destination)
                        .and_then(|d| d["provider"].as_str())
                })
                .ok_or_else(|| invalid("Missing route destination"))?;
            let description = format!(
                "{} ({}) -> {} ({}): {} {} to {}, {} ({:?})",
                route.source.node,
                provider,
                route.destination,
                target,
                route.kind,
                route.source.port,
                route.input,
                route.source.format,
                route.source.channel
            );
            if let Some(binding) = team.get_mut(&route.destination) {
                binding.review.inputs.push(description);
            } else if let Some(items) = deferred
                .get_mut(&route.destination)
                .and_then(|v| v["inputs"].as_array_mut())
            {
                items.push(json!(description));
            }
        }
    }
    Ok(Team {
        local: team,
        deferred,
    })
}

fn native_models(
    client: &mut ControlClient,
    account: &accounts::Account,
    deadline: Instant,
) -> Result<Vec<String>, String> {
    let rows = client
        .native_accounts_until(Some(account.id.clone()), deadline)
        .map_err(|e| format!("Check the selected native account: {e}"))?;
    let [native] = rows.as_slice() else {
        return Err("Select an unambiguous active native account".into());
    };
    let expected = match account.access {
        accounts::Access::Subscription => Billing::Subscription,
        accounts::Access::ApiKey => Billing::ApiKey,
        accounts::Access::Cloud => Billing::Cloud,
        accounts::Access::Unknown => {
            return Err("Set a verified billing method for this account".into());
        }
    };
    let backend = match account.provider.as_str() {
        "claude" => "claude-api-acp",
        "codex" => "codex-acp",
        _ => return Err("Choose a supported native provider".into()),
    };
    if native.id != account.id
        || native.billing != expected
        || native.provider != account.provider
        || native.backend.as_deref() != Some(backend)
    {
        return Err(format!(
            "Verify the selected {} account and its billing for {backend}",
            account.provider
        ));
    }
    if !native.features.contains(&ChatFeature::ModelCatalog) {
        return Err(format!("Install the model catalog adapter for {backend}"));
    }
    client
        .native_models_until(native.id.clone(), deadline)
        .map_err(|e| {
            format!("Verify this account's login and billing, then refresh its model catalog: {e}")
        })
}

/// Compare the host-local binding again at ticket admission, before reserving a holder.
pub(super) fn snapshot_id(team: &Team) -> Outcome<String> {
    let snapshot: Vec<_> = team
        .local
        .iter()
        .map(|(id, n)| (id, &n.review, &n.account.profile))
        .collect();
    let bytes = if team.deferred.is_empty() {
        serde_json::to_vec(&snapshot)
    } else {
        serde_json::to_vec(&(&snapshot, &team.deferred))
    }
    .map_err(invalid)?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

pub(super) fn review(
    team: &Team,
    flow: &Flow,
    workspace: &str,
    cwd: &Path,
    task: &Value,
    no_worktree: bool,
    schedule: &str,
) -> Outcome<Value> {
    let mut nodes = team.deferred.clone();
    for (id, b) in &team.local {
        nodes.insert(
            id.clone(),
            serde_json::to_value(&b.review).map_err(invalid)?,
        );
    }
    // Include private profile identity in consent without returning it in the response.
    let profiles: Vec<_> = team.local.values().map(|n| &n.account.profile).collect();
    let bytes = serde_json::to_vec(&(
        flow,
        &nodes,
        profiles,
        workspace,
        cwd,
        task,
        no_worktree,
        schedule,
    ))
    .map_err(invalid)?;
    let review = json!({"ok":true, "preview":true, "nodes":nodes, "task":task, "host":"local", "schedule":schedule,
              "workspace":workspace,"cwd":cwd,"no_worktree":no_worktree,"review":format!("{:x}", Sha256::digest(bytes))});
    if serde_json::to_vec(&review).map_err(invalid)?.len() > poimen_protocol::MAX_FRAME_LEN - 1024 {
        return Err(invalid(
            "The binding review exceeds the local frame limit. Reduce the team or task size",
        ));
    }
    Ok(review)
}

/// Construct native provider arguments from daemon policy. Overrides and arbitrary
/// vendor arguments were rejected in preflight; neither skill text nor persona can add tools.
pub(super) fn native_args(binding: &NodeBinding) -> Vec<String> {
    terminal_args(
        &binding.vendor.name,
        binding.role.ceiling(),
        binding.account.access,
    )
}

pub(in crate::server) fn terminal_args(
    provider: &str,
    ceiling: PermissionCeiling,
    billing: accounts::Access,
) -> Vec<String> {
    let read_only = ceiling == PermissionCeiling::Deny;
    let args = match provider {
        "claude" => vec![
            "--restricted",
            "--no-chrome",
            "--disable-slash-commands",
            "--settings",
            r#"{"forceLoginMethod":"console"}"#,
            "--strict-mcp-config",
            "--mcp-config",
            r#"{"mcpServers":{"poimen":{"command":"poimen","args":["mcp"]}}}"#,
            "--permission-mode",
            "dontAsk",
            "--tools",
            "Read,Glob,Grep",
            "--allowedTools",
            "mcp__poimen__poimen_task_context,mcp__poimen__poimen_topic_poll,mcp__poimen__poimen_topic_ack,mcp__poimen__poimen_topic_publish,mcp__poimen__poimen_report_done,mcp__poimen__poimen_report_blocked",
        ],
        "codex" => vec![
            "--ask-for-approval",
            "never",
            "exec",
            "--ignore-user-config",
            "--ignore-rules",
            "--no-subagents",
            "--disable",
            "multi_agent_v2",
            "--disable",
            "apps",
            "--disable",
            "plugins",
            "--web-search",
            "disabled",
            "--skip-git-repo-check",
            "--sandbox",
            if read_only {
                "read-only"
            } else {
                "workspace-write"
            },
            "-c",
            "sandbox_workspace_write.network_access=false",
            "-c",
            if billing == accounts::Access::Subscription {
                r#"forced_login_method="chatgpt""#
            } else {
                r#"forced_login_method="api""#
            },
            "-c",
            r#"mcp_servers={poimen={command="poimen",args=["mcp"],enabled_tools=["poimen_task_context","poimen_topic_poll","poimen_topic_ack","poimen_topic_publish","poimen_report_done","poimen_report_blocked"]}}"#,
        ],
        _ => unreachable!("only preflighted terminal adapters"),
    };
    args.into_iter().map(str::to_owned).collect()
}
