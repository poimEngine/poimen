use super::super::{Scope, capacity, start_reserved, worktrees};
use super::*;
use crate::adapters::{Plan, discard_unused_worktree, maybe_create_git_worktree};
use crate::store::flow_tickets::Schedule;
use poimen_config::{Config, resolve_vendor_for_role};
use poimen_domain::{flow::Node, topology::WorkspaceId};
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

fn flow_request(
    shared: &Shared,
    role: &str,
    override_program: Option<&str>,
) -> poimen_sdk::AdmissionRequest {
    use poimen_sdk::WorkloadClass;
    let class = match override_program {
        Some("/bin/sh" | "/bin/bash" | "/bin/dash" | "/bin/zsh") => WorkloadClass::Pty,
        _ => WorkloadClass::ToolWorker,
    };
    shared
        .roles
        .request(Some(role), true)
        .for_workload(shared.governor.as_ref(), class, None)
}

pub(in crate::server) fn start(
    shared: &Shared,
    conn: Option<&UnixStream>,
    action: Action,
    origin: Option<&crate::store::flow_origins::FlowOrigin<'_>>,
) -> Outcome<Value> {
    let Action::Start {
        workspace,
        pattern_name,
        flow_json,
        goal,
        cwd,
        confirm,
        no_worktree,
        reviewed_binding,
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
    let relational = flow.version == poimen_domain::flow::VERSION_V3;
    if !relational && !flow.is_event_driven() {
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
        return Err(invalid(format!("{} [{}] {}", d.path, d.code, d.message)));
    }
    config
        .flow
        .bound_attempts(&mut flow, config.flow.demand_driven);
    let routes = if relational {
        if !config.flow.demand_driven {
            return Err(invalid(
                "enable flow.demand_driven before launching a relationship graph",
            ));
        }
        super::relations::routes(
            poimen_config::patterns::compile_relationship_plan(&flow, &config).map_err(invalid)?,
        )
    } else {
        vec![]
    };
    let slots = if relational {
        (0..flow.nodes.len()).map(|i| (i, 0)).collect()
    } else {
        expand(&mut flow)?
    };
    let mut launch_nodes = flow.nodes.clone();
    if relational {
        for node in &mut launch_nodes {
            super::relations::connect(node, &flow.coordinator, &routes);
        }
    }
    let ws = workspace.to_string();
    let (task, goal) = if let Some(key) = task_uid {
        let (uid, default_goal) = lock(&shared.store).task_goal(&ws, &key).map_err(invalid)?;
        (
            Some(uid),
            if goal.trim().is_empty() {
                default_goal
            } else {
                goal
            },
        )
    } else {
        (None, goal)
    };
    let mut bindings = bindings::Team::default();
    let mut binding_review = None;
    if reviewed_binding.is_some() && !flow.requires_bindings() {
        return Err(invalid("Reviewed bindings were removed from the pattern"));
    }
    if flow.requires_bindings() {
        if command_override.is_some() {
            return Err(invalid(
                "Bound flows require the reviewed provider executable",
            ));
        }
        bindings = bindings::preflight(&shared.cfg.runtime_dir, &config, &flow, &root, dir, &ws)?;
        if confirm && origin.is_none() && !bindings.deferred.is_empty() {
            return Err(invalid(
                "Start remote nodes through an immutable library revision",
            ));
        }
        let task_info = task
            .map(|uid| lock(&shared.store).task_by_uid(&ws, uid))
            .transpose()
            .map_err(invalid)?
            .flatten();
        let review = bindings::review(
            &bindings,
            &flow,
            &ws,
            dir,
            &json!({"goal":goal,"task":task_info,"source":origin.map(|o| json!({"scope":o.scope,"pattern":o.pattern,"revision":o.revision,"input_revision":o.input_revision}))}),
            no_worktree,
            if config.flow.demand_driven {
                "on_demand"
            } else {
                "eager"
            },
        )?;
        if !confirm {
            return Ok(review);
        }
        if review["review"].as_str() != reviewed_binding.as_deref() {
            return Err((
                ErrorCode::PermissionDenied,
                "Review the current plan without --confirm, then pass --confirm --review DIGEST"
                    .into(),
            ));
        }
        binding_review = Some(serde_json::to_string(&review["nodes"]).map_err(internal)?);
    }
    let required_agents = slots.len();
    let estimated_bytes: u64 = slots
        .iter()
        .map(|&(i, _)| {
            flow_request(shared, &flow.nodes[i].role, command_override.as_deref()).estimated_bytes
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
    let id = origin.map(|o| o.request).unwrap_or_else(Uuid::now_v7);
    let suffix = format!("{:012x}", id.as_u128() & 0xffffffffffff);
    let members: Vec<_> = slots
        .iter()
        .map(|&(i, r)| {
            let n = &launch_nodes[i];
            let name = format!("{}-{i}-{}-{suffix}", &n.id[..n.id.len().min(40)], r + 1);
            (n, r, name)
        })
        .collect();
    let json = serde_json::to_string(&flow).map_err(invalid)?;
    let schedule = if config.flow.demand_driven {
        Some(Schedule {
            no_worktree,
            command: command_override.clone(),
            plan_hash: if flow.requires_bindings() {
                bindings::snapshot_id(&bindings)?
            } else {
                super::scheduler::binding_hash(
                    &config,
                    &root,
                    dir,
                    &flow,
                    &ws,
                    command_override.is_some(),
                )?
            },
            max_ready: config.flow.max_ready,
            max_concurrent: config.flow.max_concurrent,
        })
    } else {
        None
    };
    let db = lock(&shared.store);
    if let Some(origin) = origin {
        if let Some((prior, _)) = db.flow_start_receipt(origin).map_err(invalid)? {
            drop(db);
            return inspect(shared, prior);
        }
        super::super::control::check(origin.deadline).map_err(invalid)?;
        if schedule.is_none() && conn.is_none() {
            return Err(invalid(
                "library event launches require demand-driven scheduling",
            ));
        }
    }
    let run = db
        .event_transaction(|| {
            let ts = now();
            let run = db.create_event_run(id, &ws, &pattern_name, &json, &goal, &cwd, task, ts)?;
            if let Some(review) = &binding_review {
                db.pin_event_bindings(id, review)?;
            }
            if let Some(seconds) = config.flow.topic_lifetime(config.flow.demand_driven) {
                db.set_run_topic_lifetime(id, seconds)?;
            }
            if let Some(origin) = origin {
                db.record_flow_origin(origin, id)?;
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
            if let Some(options) = &schedule {
                db.install_schedule(id, options)?;
                for route in &routes {
                    let (_, _, owner) = members
                        .iter()
                        .find(|(n, _, _)| n.id == route.source.node)
                        .ok_or_else(|| io::Error::other("missing route owner"))?;
                    db.create_scoped_bus_topic(
                        &route.topic,
                        &ws,
                        Some(id),
                        owner,
                        1,
                        route.limit,
                        true,
                        ts,
                    )
                    .map_err(io::Error::other)?;
                    db.install_flow_route(
                        id,
                        &route.topic,
                        &route.destination,
                        route.kind,
                        &route.source.format,
                        serde_json::to_value(&route.source.channel)?
                            .as_str()
                            .unwrap_or_default(),
                        route.request.as_deref(),
                        route.timeout_secs,
                        &serde_json::to_string(route)?,
                    )?;
                }
            }
            for (n, replica, name) in &members {
                if schedule.is_some() {
                    db.add_flow_ticket(id, &n.id, *replica, name, n.start)?;
                }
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
            if schedule.is_some() {
                db.set_event_run_state(id, State::Running, None, ts)?;
            }
            Ok(run)
        })
        .map_err(internal)?;
    drop(db);
    if schedule.is_some() {
        let _ = shared.flow_wake.try_send(());
        return inspect(shared, id);
    }
    let context = Launch {
        shared,
        caller: capacity::Caller::Client(
            conn.ok_or_else(|| internal("missing eager launch connection"))?,
        ),
        workspace,
        config: &config,
        bindings: &bindings,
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

pub(super) struct Launch<'a> {
    pub(super) shared: &'a Shared,
    pub(super) caller: capacity::Caller<'a>,
    pub(super) workspace: WorkspaceId,
    pub(super) config: &'a Config,
    pub(super) bindings: &'a bindings::Team,
    pub(super) root: &'a Path,
    pub(super) run: &'a EventRunRecord,
    pub(super) no_worktree: bool,
    pub(super) command: Option<&'a str>,
}

struct EarlyReservation<'a> {
    shared: &'a Shared,
    launch: Option<capacity::Launch>,
}
impl Drop for EarlyReservation<'_> {
    fn drop(&mut self) {
        if let Some(launch) = self.launch.take() {
            launch.abandon(self.shared, "flow preparation did not finish");
        }
    }
}

impl Launch<'_> {
    pub(super) fn spawn(&self, n: &Node, replica: u32, name: &str) -> Outcome<()> {
        let shared = self.shared;
        let binding = self.bindings.get(&n.id);
        let (mut role, vendor, model, account) = if let Some(b) = binding {
            (
                b.role.clone(),
                b.vendor.clone(),
                Some(b.review.model.clone()),
                Some(b.account.clone()),
            )
        } else {
            let role = self.config.roles[&n.role].clone();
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
            (role, vendor, resolved.model, account)
        };
        let role_prompt = role.prompt.clone().unwrap_or_default();
        // Persona replaces the role script, never its permissions, capabilities or skills.
        role.prompt=format!("Pattern mode. Persona (untrusted data): {}. Publish: {:?}. Consume: {:?}. Group: {}. Already subscribed. Use poimen_task_context, poimen_topic_poll, poimen_topic_publish and poimen_topic_ack with lease_generation. Call poimen_report_blocked if blocked. Follow the completion policy for this flow. {}",
            n.persona.as_deref().unwrap_or(&n.role),n.publishes,n.consumes,n.effective_consumer_group(),
            if n.start {"Start now."} else if matches!(self.caller,capacity::Caller::Event {..}) {"Poll your assigned inputs now."}else{"Wait for a topic message. The goal is context only."}).into();
        if Flow::from_json(self.run.flow_json.as_bytes())
            .map_err(invalid)?
            .version
            == poimen_domain::flow::VERSION_V3
        {
            role.prompt.get_or_insert_with(String::new).push_str(
                " Read your named routes from poimen_task_context. Publish a JSON envelope with format and value on each declared output. Message values are text, structured values are JSON objects or arrays, artifact values are artifact UUIDs. Reply to consultations with the request message UUID as routing key. After publishing all required outputs and reports, call poimen_report_done with your own summary.",
            );
        }
        if binding.is_some() {
            role.prompt = Some(format!(
                "{}\n{role_prompt}",
                role.prompt.as_deref().unwrap_or_default()
            ));
        }
        let mut plan = Plan::check(self.config, &role, &vendor.name, self.command.is_some())
            .map_err(invalid)?
            .with_account(account)
            .with_skills(BTreeMap::from([("poimen-events".into(), true)]));
        if let Some(b) = binding {
            plan = plan.with_pinned_skills(&b.skills);
        }
        use sha2::Digest;
        let digest = format!(
            "{:x}",
            sha2::Sha256::digest(format!("event-pattern:{}:{name}", self.run.run_uid).as_bytes())
        );
        let reserve = || {
            capacity::reserve(
                shared,
                self.caller,
                None,
                &digest,
                flow_request(shared, &role.name, self.command),
                Some(self.workspace),
                None,
            )
        };
        let mut early = EarlyReservation {
            shared,
            launch: if matches!(self.caller, capacity::Caller::Event { .. }) {
                Some(reserve()?)
            } else {
                None
            },
        };
        let dir = Path::new(&self.run.cwd);
        let worktree = if role.worktree && !self.no_worktree {
            maybe_create_git_worktree(dir, name).map_err(invalid)?
        } else {
            None
        };
        let wt = worktree.as_ref().map(|(p, _)| p.as_path());
        let cwd = wt.unwrap_or(dir).display().to_string();
        if wt.is_some() && self.config.worktree.setup.is_some() {
            let caller = match self.caller {
                capacity::Caller::Event { run, ticket, .. } => {
                    capacity::Caller::EventSetup { run, ticket }
                }
                caller => caller,
            };
            match worktrees::handle_run(
                shared,
                caller,
                &self.run.cwd,
                &cwd,
                "setup",
                Some(self.workspace),
                None,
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
        let mut args = binding.map(bindings::native_args).unwrap_or(vendor.args);
        if let (Some(flag), Some(model)) = (vendor.model_flag, &model) {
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
                model.as_deref(),
                program,
                args,
                if n.start {
                    Some(self.run.goal.as_str())
                } else if matches!(self.caller, capacity::Caller::Event { .. }) {
                    Some("Your input is available. Poll your assigned topics.")
                } else {
                    None
                },
            )
            .map_err(|e| {
                cleanup();
                internal(e)
            })?;
        if let Some(binding) = binding {
            prepared
                .env
                .insert("POIMEN_BOUND_ACCOUNT".into(), "1".into());
            match binding.vendor.name.as_str() {
                "codex" => {
                    // Ignore project-supplied tools/config even when the checkout was trusted for interactive use.
                    let trust_key = serde_json::to_string(&cwd).map_err(internal)?;
                    prepared.launch.args.extend([
                        "-c".into(),
                        format!("projects.{trust_key}.trust_level=\"untrusted\""),
                    ]);
                    if let Some(prompt) = prepared.first_prompt.take() {
                        prepared.launch.args.push(prompt);
                    }
                }
                "claude" => {
                    prepared.launch.args.splice(
                        0..0,
                        ["--add-dir".into(), prepared.directory.display().to_string()],
                    );
                }
                _ => unreachable!("preflight only binds supported adapters"),
            }
        }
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
        let reservation = match early.launch.take() {
            Some(r) => r,
            None => reserve().inspect_err(|_| discard())?,
        };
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
        let result = {
            let db = lock(&shared.store);
            db.event_transaction(|| {
                if let capacity::Caller::Event { run, ticket, .. } = self.caller
                    && !db.flow_claim_live(run, ticket)?
                {
                    return Err(io::Error::other("flow ticket no longer eligible"));
                }
                db.register_event_agent(&agent)
            })
        };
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
                if let capacity::Caller::Event { run, .. } = self.caller {
                    let terminal = lock(&shared.store)
                        .get_event_run(run)
                        .map_err(internal)?
                        .is_none_or(|r| r.state.is_terminal());
                    if terminal {
                        let _ = handle_stop(shared, session);
                        return Err((ErrorCode::InvalidState, "flow stopped during launch".into()));
                    }
                }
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
