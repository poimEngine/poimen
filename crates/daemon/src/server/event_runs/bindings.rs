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

pub(super) type Team = BTreeMap<String, NodeBinding>;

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
    .resolve(flow, |account| {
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
            let provider = team[&route.source.node].review.provider.clone();
            let target = &mut team
                .get_mut(&route.destination)
                .ok_or_else(|| invalid("Missing route destination"))?
                .review;
            target.inputs.push(format!(
                "{} ({}) -> {} ({}): {} {} to {}, {} ({:?})",
                route.source.node,
                provider,
                route.destination,
                target.provider,
                route.kind,
                route.source.port,
                route.input,
                route.source.format,
                route.source.channel
            ));
        }
    }
    Ok(team)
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
        .iter()
        .map(|(id, n)| (id, &n.review, &n.account.profile))
        .collect();
    Ok(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&snapshot).map_err(invalid)?)
    ))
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
    let nodes: BTreeMap<_, _> = team.iter().map(|(id, n)| (id, &n.review)).collect();
    // Include private profile identity in consent without returning it in the response.
    let profiles: Vec<_> = team.values().map(|n| &n.account.profile).collect();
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
    let read_only = binding.role.ceiling() == PermissionCeiling::Deny;
    let args = match binding.vendor.name.as_str() {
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
            if binding.account.access == accounts::Access::Subscription {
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
