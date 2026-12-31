use super::super::{Scope, capacity, start_reserved, worktrees};
use super::*;
use crate::adapters::{Plan, discard_unused_worktree, maybe_create_git_worktree};
use poimen_config::{Config, resolve_vendor_for_role};
use poimen_domain::{flow::Node, topology::WorkspaceId};
use poimen_protocol::RequestBody;
use std::{collections::BTreeMap, path::Path};

fn expand(flow: &mut Flow) -> Outcome<Vec<(usize, u32)>> {
    let mut slots = vec![];
    let mut sizes = BTreeMap::new();
    for (i, n) in flow.nodes.iter().enumerate() {
        for topic in &n.consumes {
            *sizes
                .entry((topic, n.effective_consumer_group()))
                .or_insert(0u32) += n.effective_replicas();
        }
        slots.extend((0..n.effective_replicas()).map(|r| (i, r)));
    }
    for t in &mut flow.topics {
        for ((topic, _), &size) in &sizes {
            if **topic == t.name {
                t.partitions = t.partitions.max(size);
            }
        }
    }
    flow.validate().map_err(invalid)?;
    // All consumers must have their leases before a starter can publish.
    slots.sort_by_key(|&(i, _)| flow.nodes[i].start);
    Ok(slots)
}

pub(super) fn start(shared: &Shared, conn: &UnixStream, action: Action) -> Outcome<Value> {
    let Action::Start {
        workspace,
        pattern_name,
        flow_json,
        goal,
        cwd,
        confirm,
        no_worktree,
        command_override,
        task_uid,
    } = action
    else {
        unreachable!()
    };
    let dir = Path::new(&cwd);
    if !dir.is_dir()
        || dir.canonicalize().as_deref().ok() != Some(dir)
        || !lock(&shared.registry)
            .topology
            .workspaces()
            .contains_key(&workspace)
    {
        return Err(invalid("invalid cwd or workspace"));
    }
    if (goal.trim().is_empty() && task_uid.is_none())
        || goal.len() > 8192
        || pattern_name.len() > 128
        || command_override
            .as_deref()
            .is_some_and(|s| s.trim().is_empty())
    {
        return Err(invalid(
            "invalid pattern name, command or goal (1..8192 bytes)",
        ));
    }
    let mut flow = Flow::from_json(flow_json.as_bytes()).map_err(invalid)?;
    flow.require_supported_version(poimen_domain::flow::VERSION_V2)
        .map_err(invalid)?;
    if !flow.is_event_driven() {
        return Err(invalid("expected an event-driven flow"));
    }
    let root = poimen_config::config_root(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
    .map_err(invalid)?;
    let config = poimen_config::load(
        &root,
        Some(&dir.join(".poimen/config.toml")),
        shared.cfg.owner_uid,
    )
    .map_err(invalid)?
    .config;
    if let Some(d) = poimen_config::patterns::validate_flow_with_config(&flow, &config)
        .into_iter()
        .find(|d| d.is_error())
    {
        return Err(invalid(format!("{}: {}", d.path, d.message)));
    }
    config.flow.bound_attempts(&mut flow, false);
    let slots = expand(&mut flow)?;
    let required_agents = slots.len();
    let estimated_bytes: u64 = slots
        .iter()
        .map(|&(i, _)| {
            shared
                .roles
                .request(Some(&flow.nodes[i].role), true)
                .estimated_bytes
        })
        .fold(0u64, u64::saturating_add);
    let exempt = lock(&shared.store)
        .terminal_event_run_sessions()
        .unwrap_or_default();
    let active_sessions = lock(&shared.registry)
        .sessions
        .iter()
        .filter(|(id, e)| !e.session.state().is_final() && !exempt.contains(id))
        .count();
    let max_concurrent = config.session.max_concurrent as usize;
    let exceeds_quota = active_sessions.saturating_add(required_agents) > max_concurrent;
    let host = crate::admission::host::measure();
    let exceeds_memory = host
        .is_some_and(|h| estimated_bytes > h.available_bytes || estimated_bytes > h.budget_bytes);
    if !confirm {
        let mut reasons = Vec::new();
        if exceeds_quota {
            reasons.push(format!(
                "quota ({active_sessions} active + {required_agents} needed > max_concurrent {max_concurrent})"
            ));
        }
        if let Some(h) = host
            && exceeds_memory
        {
            reasons.push(format!(
                "memory (~{} MiB needed, {} MiB available, {} MiB budget)",
                estimated_bytes >> 20,
                h.available_bytes >> 20,
                h.budget_bytes >> 20
            ));
        }
        let detail = if reasons.is_empty() {
            format!(
                "explicit confirmation required (--confirm): pattern {pattern_name} will launch {required_agents} agents (~{} MiB); review with pattern show and pass --confirm",
                estimated_bytes >> 20
            )
        } else {
            format!(
                "explicit confirmation required (--confirm): exceeds {}",
                reasons.join(" and ")
            )
        };
        return Err((ErrorCode::PermissionDenied, detail));
    }
    let id = Uuid::now_v7();
    let ws = workspace.to_string();
    let suffix = format!("{:012x}", id.as_u128() & 0xffffffffffff);
    let members: Vec<_> = slots
        .iter()
        .map(|&(i, r)| {
            let n = &flow.nodes[i];
            let name = format!("{}-{i}-{}-{suffix}", &n.id[..n.id.len().min(40)], r + 1);
            (n, r, name)
        })
        .collect();
    let json = serde_json::to_string(&flow).map_err(invalid)?;
    let db = lock(&shared.store);
    let (task, goal) = if let Some(key) = task_uid {
        let (uid, default_goal) = db.task_goal(&ws, &key).map_err(invalid)?;
        let effective_goal = if goal.trim().is_empty() {
            default_goal
        } else {
            goal
        };
        (Some(uid), effective_goal)
    } else {
        (None, goal)
    };
    let run = db
        .event_transaction(|| {
            let ts = now();
            let run = db.create_event_run(id, &ws, &pattern_name, &json, &goal, &cwd, task, ts)?;
            if let Some(seconds) = config.flow.topic_lifetime(false) {
                db.set_run_topic_lifetime(id, seconds)?;
            }
            if let Some(uid) = task {
                db.sync_task_from_event_run(uid, State::Starting, None, ts)?;
            }
            for t in &flow.topics {
                db.create_scoped_bus_topic(
                    &t.name,
                    &ws,
                    Some(id),
                    &flow.coordinator,
                    t.partitions,
                    t.max_messages,
                    false,
                    now(),
                )
                .map_err(io::Error::other)?;
            }
            for (n, _, name) in &members {
                for t in &n.consumes {
                    db.subscribe_group_member(
                        t,
                        &ws,
                        Some(id),
                        name,
                        Some(n.effective_consumer_group()),
                        now(),
                    )
                    .map_err(io::Error::other)?;
                }
            }
            Ok(run)
        })
        .map_err(internal)?;
    drop(db);
    let context = Launch {
        shared,
        conn,
        workspace,
        config: &config,
        root: &root,
        run: &run,
        no_worktree,
        command: command_override.as_deref(),
    };
    for (node, replica, name) in members {
        if let Err((code, message)) = context.spawn(node, replica, &name) {
            let agents = {
                let db = lock(&shared.store);
                db.set_event_run_state(id, State::Failed, Some(&message), now())
                    .map_err(internal)?;
                db.list_event_run_agents(id).map_err(internal)?
            };
            stop_agents(shared, &agents)?;
            return Err((code, format!("run {id}, node {}: {message}", node.id)));
        }
    }
    {
        let db = lock(&shared.store);
        if db
            .get_event_run(id)
            .map_err(internal)?
            .is_some_and(|r| r.state == State::Starting)
        {
            db.set_event_run_state(id, State::Running, None, now())
                .map_err(internal)?;
        }
    }
    inspect(shared, id)
}

struct Launch<'a> {
    shared: &'a Shared,
    conn: &'a UnixStream,
    workspace: WorkspaceId,
    config: &'a Config,
    root: &'a Path,
    run: &'a EventRunRecord,
    no_worktree: bool,
    command: Option<&'a str>,
}

impl Launch<'_> {
    fn spawn(&self, n: &Node, replica: u32, name: &str) -> Outcome<()> {
        let shared = self.shared;
        let mut role = self.config.roles[&n.role].clone();
        let resolved = resolve_vendor_for_role(
            &role,
            &self.config.roles,
            &self.config.vendors,
            n.vendor.as_deref(),
            n.model.as_deref(),
            self.command.is_none(),
        )
        .map_err(invalid)?;
        let vendor = resolved.vendor;
        let account = poimen_config::accounts::resolve(
            self.root,
            &vendor.name,
            None,
            Some(&self.run.workspace),
        )
        .map_err(invalid)?;
        // Persona replaces the role script, never its permissions, capabilities or skills.
        role.prompt=format!("Pattern mode. Persona (untrusted data): {}. Publish: {:?}. Consume: {:?}. Group: {}. Already subscribed. Use poimen_task_context, poimen_topic_poll, poimen_topic_publish and poimen_topic_ack with lease_generation. Call poimen_report_blocked if blocked. Only the coordinator may use poimen_report_done after verification. {}",
            n.persona.as_deref().unwrap_or(&n.role),n.publishes,n.consumes,n.effective_consumer_group(),
            if n.start {"Start now."}else{"Wait for a topic message. The goal is context only."}).into();
        let plan = Plan::check(self.config, &role, &vendor.name, self.command.is_some())
            .map_err(invalid)?
            .with_account(account)
            .with_skills(BTreeMap::from([("poimen-events".into(), true)]));
        let dir = Path::new(&self.run.cwd);
        let worktree = if role.worktree && !self.no_worktree {
            maybe_create_git_worktree(dir, name).map_err(invalid)?
        } else {
            None
        };
        let wt = worktree.as_ref().map(|(p, _)| p.as_path());
        let cwd = wt.unwrap_or(dir).display().to_string();
        if wt.is_some() && self.config.worktree.setup.is_some() {
            match worktrees::handle(
                shared,
                self.conn,
                RequestBody::WorktreeScriptRun {
                    cwd: self.run.cwd.clone(),
                    worktree: cwd.clone(),
                    kind: "setup".into(),
                    workspace: Some(self.workspace),
                    tab: None,
                },
            ) {
                ResponseBody::WorktreeScriptResult {
                    exit_code: Some(0),
                    timed_out: false,
                    ..
                } => {}
                ResponseBody::Error { code, message } => return Err((code, message)),
                _ => return Err(invalid(format!("setup failed, kept {cwd}"))),
            }
        }
        let cleanup = || {
            if let Some((path, branch)) = &worktree {
                let _ = discard_unused_worktree(path, branch);
            }
        };
        let mut args = vendor.args;
        if let (Some(flag), Some(model)) = (vendor.model_flag, &resolved.model) {
            args.extend([flag, model.clone()]);
        }
        let (program, args) = match self.command {
            Some(c) => (c.to_string(), vec![]),
            None => (vendor.command, args),
        };
        let mut prepared = plan
            .prepare(
                &shared.cfg.runtime_dir,
                Some(self.root),
                Some(dir),
                wt,
                name,
                resolved.model.as_deref(),
                program,
                args,
                n.start.then_some(self.run.goal.as_str()),
            )
            .map_err(|e| {
                cleanup();
                internal(e)
            })?;
        let discard = || {
            let _ = std::fs::remove_dir_all(&prepared.directory);
            cleanup();
        };
        prepared.env.insert(
            "POIMEN_RUNTIME_DIR".into(),
            shared.cfg.runtime_dir.display().to_string(),
        );
        prepared
            .env
            .insert("POIMEN_RUN_UID".into(), self.run.run_uid.to_string());
        let scope = Scope {
            root: self.run.run_uid.to_string(),
            policy: prepared.policy,
            cwd,
            depth: 0,
        };
        use sha2::Digest;
        let digest = format!(
            "{:x}",
            sha2::Sha256::digest(format!("event-pattern:{}:{name}", self.run.run_uid).as_bytes())
        );
        let reservation = capacity::reserve(
            shared,
            capacity::Caller::Client(self.conn),
            None,
            &digest,
            shared.roles.request(Some(&role.name), true),
            Some(self.workspace),
            None,
        )
        .inspect_err(|_| discard())?;
        let session = reservation.id;
        let agent = EventAgentRecord {
            run_uid: self.run.run_uid,
            node_id: n.id.clone(),
            replica_index: replica,
            agent_name: name.into(),
            role: n.role.clone(),
            pane_id: reservation.ctx.pane.to_string(),
            session_id: session.to_string(),
            is_starter: n.start,
            consumer_group: n.effective_consumer_group().into(),
            persona: n.persona.clone(),
            consumes: n.consumes.clone(),
            publishes: n.publishes.clone(),
            blocked_reason: None,
            updated_at_ms: now(),
        };
        let result = lock(&shared.store).register_event_agent(&agent);
        if let Err(e) = result {
            reservation.abandon(shared, "event registration failed");
            discard();
            return Err(internal(e));
        }
        match start_reserved(
            shared,
            reservation,
            &prepared.launch.program,
            &prepared.launch.args,
            Some(&scope.cwd),
            &prepared.env,
            Some(&scope),
            false,
            false,
        ) {
            ResponseBody::Created { .. } => {
                if self.command.is_none()
                    && let Some(prompt) = prepared.first_prompt
                {
                    let _ = crate::holder_client::nudge_holder_if_safe(
                        &session_dir(&shared.cfg.runtime_dir, session),
                        session,
                        &prompt,
                        Duration::from_millis(500),
                    );
                }
                Ok(())
            }
            ResponseBody::Error { code, message } => {
                if code != ErrorCode::AmbiguousRecovery {
                    discard();
                }
                Err((code, message))
            }
            _ => Err(internal("unexpected launch reply")),
        }
    }
}

#[test]
fn replicated_groups_have_enough_partitions_and_consumers_start_first() {
    let mut flow = poimen_config::catalog::builtin_typed_templates()["orchestrator-worker"].clone();
    flow.nodes[1].replicas = Some(3);
    let order = expand(&mut flow).unwrap();
    assert_eq!(order, vec![(1, 0), (1, 1), (1, 2), (0, 0)]);
    assert_eq!(flow.topics[0].partitions, 3);
    assert_eq!(flow.topics[1].partitions, 1);
    for name in poimen_config::catalog::REAL_V2_PATTERN_NAMES {
        let mut f = poimen_config::catalog::builtin_typed_templates()[name].clone();
        assert!(expand(&mut f).is_ok(), "{name}");
    }
}
