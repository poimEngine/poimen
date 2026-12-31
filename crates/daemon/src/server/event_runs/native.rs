use super::*;
use crate::store::{event_runs::EventRunRecord, flow_tickets::FlowTicket};
use poimen_config::{Config, PermissionCeiling, accounts};
use poimen_domain::flow::Node;
use poimen_protocol::v2::threads::PermissionMode;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Deserialize)]
struct Selection {
    role: String,
    provider: String,
    model: String,
    account_id: String,
    ceiling: String,
    skills: BTreeMap<String, String>,
    worktree: bool,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn open(
    shared: &Arc<Shared>,
    t: &FlowTicket,
    run: &EventRunRecord,
    node: &Node,
    cfg: &Config,
    root: &Path,
    no_worktree: bool,
    selected: Value,
) -> Outcome<()> {
    let selected: Selection = serde_json::from_value(selected).map_err(invalid)?;
    if selected.role != node.role {
        return Err(denied());
    }
    let role = cfg.roles.get(&node.role).ok_or_else(denied)?;
    let cap = PermissionCeiling::parse_str(&selected.ceiling).ok_or_else(denied)?;
    if cap > role.ceiling() || cap > cfg.threads.permission_ceiling {
        return Err(denied());
    }
    let backend = match selected.provider.as_str() {
        "codex" => "codex-acp",
        "claude" => "claude-api-acp",
        _ => return Err(invalid("unsupported native provider")),
    };
    let account = accounts::resolve(
        root,
        &selected.provider,
        Some(&selected.account_id),
        Some(&run.workspace),
    )
    .map_err(invalid)?
    .ok_or_else(denied)?;
    if account.id != selected.account_id {
        return Err(denied());
    }
    let project = Path::new(&run.cwd);
    let catalog = poimen_config::load_skill_catalog(
        Some(&poimen_config::user_skills_dir(root)),
        Some(&poimen_config::project_skills_dir(project)),
        &cfg.skills,
    )
    .map_err(invalid)?;
    let mut skills = BTreeMap::new();
    for (name, digest) in &selected.skills {
        let doc = catalog
            .get(name)
            .filter(|s| !s.is_disabled)
            .ok_or_else(denied)?
            .to_markdown();
        if format!("{:x}", Sha256::digest(&doc)) != *digest {
            return Err(denied());
        }
        skills.insert(name, doc);
    }
    let routes = lock(&shared.store)
        .flow_route_descriptors(run.run_uid)
        .map_err(internal)?
        .into_iter()
        .filter(|r| r["source"]["node"] == node.id || r["destination"] == node.id)
        .collect::<Vec<_>>();
    let seed=json!({"node":node.id,"role":role.name,"persona":node.persona,"skills":skills,
        "goal":if node.start {Some(&run.goal)} else {None},"routes":routes,
        "response":"Return only one JSON object with a deliveries array and an optional complete summary. Each delivery requires topic, format and value. A consultation reply also requires reply_to (request message UUID). Publish only your assigned outputs. Use an empty deliveries array to wait. Complete only after required outputs and reports. The coordinator waits for its children."}).to_string();
    if seed.len() > 16 * 1024 {
        return Err(invalid("approved instructions exceed the flow chat budget"));
    }
    let cwd = if selected.worktree && !no_worktree {
        let existing = lock(&shared.store)
            .native_path(t.attempt_uid)
            .map_err(internal)?;
        match existing {
            Some(Some(cwd)) => PathBuf::from(cwd),
            Some(None) => {
                return Err((
                    ErrorCode::AmbiguousRecovery,
                    "worktree preparation was interrupted; reconcile its directory".into(),
                ));
            }
            None => {
                lock(&shared.store)
                    .reserve_native_path(t.attempt_uid)
                    .map_err(internal)?;
                let chosen = crate::adapters::maybe_create_git_worktree(project, &t.agent_name)
                    .map_err(invalid)?
                    .map(|(p, _)| p)
                    .unwrap_or_else(|| project.to_owned());
                if chosen != project && cfg.worktree.setup.is_some() {
                    let ws = run.workspace.parse().map_err(invalid)?;
                    let result = super::super::worktrees::handle_run(
                        shared,
                        super::super::capacity::Caller::EventSetup {
                            run: t.run_uid,
                            ticket: t.attempt_uid,
                        },
                        &run.cwd,
                        &chosen.to_string_lossy(),
                        "setup",
                        Some(ws),
                        None,
                    );
                    if !matches!(
                        result,
                        ResponseBody::WorktreeScriptResult {
                            exit_code: Some(0),
                            timed_out: false,
                            ..
                        }
                    ) {
                        return Err(invalid("native worktree setup failed"));
                    }
                }
                lock(&shared.store)
                    .complete_native_path(
                        t.attempt_uid,
                        chosen
                            .to_str()
                            .ok_or_else(|| invalid("invalid worktree path"))?,
                    )
                    .map_err(internal)?;
                chosen
            }
        }
    } else {
        project.to_owned()
    };
    let owner = lock(&shared.registry).topology.machine().clone();
    let mode = PermissionMode::parse(cap.as_str()).ok_or_else(denied)?;
    let ws = run.workspace.parse().map_err(invalid)?;
    let mut db = lock(&shared.store);
    if !db
        .flow_claim_live(run.run_uid, t.attempt_uid)
        .map_err(internal)?
    {
        return Err(denied());
    }
    let thread = t.attempt_uid;
    db.create_thread_with_account(
        &owner,
        ws,
        thread,
        &format!("{} / {}", run.pattern_name, node.id),
        &cwd,
        Some(&node.role),
        Some(mode),
        Some((&selected.provider, &account.id)),
    )
    .map_err(|e| invalid(e.code()))?;
    db.bind_flow_chat(
        thread,
        run.run_uid,
        cfg.flow.max_turns,
        cfg.flow.stream_buffer_bytes,
        &selected.model,
    )
    .map_err(|e| invalid(e.code()))?;
    db.open_native_attempt(t.attempt_uid, thread, backend, &seed, node.start)
        .map_err(internal)
}

pub(super) fn advance(shared: &Arc<Shared>) -> io::Result<bool> {
    let Some(work) = lock(&shared.store).native_work(now())? else {
        return Ok(false);
    };
    let close = work.close;
    let result = if close {
        super::super::conversation::stop_agent(shared, work.thread).map_err(io::Error::other)
    } else {
        advance_turn(shared, &work)
    };
    let db = lock(&shared.store);
    db.native_sleep(work.thread, now() + 500, close && result.is_ok())?;
    if let Err(error) = result
        && !close
        && db
            .get_event_run(work.run)?
            .is_some_and(|r| r.state == State::Running)
    {
        db.set_event_run_state(work.run, State::Stalled, Some(&error.to_string()), now())?;
    }
    Ok(true)
}

fn advance_turn(shared: &Arc<Shared>, work: &crate::store::flow_native::Work) -> io::Result<()> {
    let Some(turn) = lock(&shared.store).native_turn(work)? else {
        return Ok(());
    };
    if turn.offered {
        super::super::conversation::send(
            shared,
            work.thread,
            turn.id,
            &turn.prompt,
            Some(&work.backend),
            None,
            None,
        )
        .map_err(io::Error::other)?;
        lock(&shared.store).native_accepted(turn.id)?;
    }
    lock(&shared.store).apply_native_turn(work, turn.id, now())
}
