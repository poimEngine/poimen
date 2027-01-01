//! The SQLite writer owns eligibility. The worker releases it before configuration I/O, governor
//! sampling or a holder launch. Wakes coalesce because all dispatch state survives in the store.
use super::*;
use crate::store::flow_tickets::FlowTicket;
use poimen_config::Config;
use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::{Weak, mpsc::Receiver};

pub(in crate::server) fn start_scheduler(weak: Weak<Shared>, wake: Receiver<()>) -> io::Result<()> {
    std::thread::Builder::new()
        .name("flow-admission".into())
        .spawn(move || {
            loop {
                let Some(shared) = weak.upgrade() else { break };
                let result = step(&shared);
                drop(shared);
                match result {
                    Ok(true) => continue,
                    Ok(false) => {}
                    Err(e) => eprintln!("flow scheduler: {e}"),
                }
                if let Err(std::sync::mpsc::RecvTimeoutError::Disconnected) =
                    wake.recv_timeout(Duration::from_secs(2))
                {
                    break;
                }
            }
        })?;
    Ok(())
}

pub(super) fn binding_hash(
    config: &Config,
    root: &Path,
    dir: &Path,
    flow: &Flow,
    ws: &str,
    fixture: bool,
) -> Outcome<String> {
    let skills = poimen_config::load_skill_catalog(
        Some(&poimen_config::user_skills_dir(root)),
        Some(&poimen_config::project_skills_dir(dir)),
        &config.skills,
    )
    .map_err(invalid)?;
    let mut hash = Sha256::new();
    hash.update(format!(
        "flow-bindings-v2:{:?}:{:?}:{:?}:{:?}:{skills:?}",
        config.roles, config.vendors, config.threads.permission_ceiling, config.worktree
    ));
    for n in &flow.nodes {
        let role = config
            .roles
            .get(&n.role)
            .ok_or_else(|| invalid(format!("missing role {}", n.role)))?;
        let resolved = poimen_config::resolve_vendor_for_role(
            role,
            &config.roles,
            &config.vendors,
            n.vendor.as_deref(),
            n.model.as_deref(),
            !fixture,
        )
        .map_err(invalid)?;
        if !fixture && resolved.used_fallback {
            return Err(invalid(format!(
                "node {} requires an explicit provider choice; its configured provider is unavailable",
                n.id
            )));
        }
        let account = poimen_config::accounts::resolve(root, &resolved.vendor.name, None, Some(ws))
            .map_err(invalid)?;
        if !fixture && account.is_none() {
            return Err(denied_binding(&n.id, &resolved.vendor.name));
        }
        hash.update(
            serde_json::to_vec(&(&n.id, &resolved.vendor.name, &resolved.model, &account))
                .map_err(invalid)?,
        );
    }
    Ok(format!("{:x}", hash.finalize()))
}

fn denied_binding(node: &str, vendor: &str) -> Failure {
    (
        ErrorCode::PermissionDenied,
        format!("bind an account for {vendor} before starting node {node}"),
    )
}

fn step(shared: &std::sync::Arc<Shared>) -> io::Result<bool> {
    lock(&shared.store).expire_flow_consultations(now())?;
    let retiring = lock(&shared.store).retiring_flow_holder(now())?;
    if let Some((attempt, session)) = retiring {
        let id = SessionId::new(session);
        let owned = lock(&shared.registry)
            .sessions
            .get(&id)
            .is_some_and(|s| s.attempt == Some(attempt) && !s.session.state().is_final());
        if owned {
            let _ = handle_stop(shared, id);
        }
        lock(&shared.store).defer_flow_cleanup(attempt, now() + 2000)?;
    }
    let native_advanced = super::native::advance(shared)?;
    let Some(ticket) = lock(&shared.store).claim_flow_ticket(now())? else {
        return Ok(native_advanced);
    };
    let attempt = ticket.attempt_uid;
    let run = ticket.run_uid;
    let outcome = spawn(shared, &ticket);
    let db = lock(&shared.store);
    db.event_transaction(|| match outcome {
        Ok(()) => db.finish_flow_claim(attempt, "started", None, 0),
        Err((ErrorCode::ResourceCapacity, reason)) if !db.flow_attempt_reserved(attempt)? => {
            db.finish_flow_claim(attempt, "ready", Some(&reason), now() + 1000)
        }
        Err((code, reason)) => {
            let live = db.flow_claim_live(run, attempt)?;
            db.finish_flow_claim(
                attempt,
                if code == ErrorCode::AmbiguousRecovery {
                    "uncertain"
                } else {
                    "failed"
                },
                Some(&reason),
                0,
            )?;
            if live {
                db.set_event_run_state(run, State::Stalled, Some(&reason), now())?;
            }
            Ok(())
        }
    })?;
    Ok(true)
}

fn spawn(shared: &std::sync::Arc<Shared>, t: &FlowTicket) -> Outcome<()> {
    let (run, options) = {
        let db = lock(&shared.store);
        if !db
            .flow_claim_live(t.run_uid, t.attempt_uid)
            .map_err(internal)?
        {
            return Err((ErrorCode::ResourceCapacity, "admission paused".into()));
        }
        (
            db.get_event_run(t.run_uid)
                .map_err(internal)?
                .ok_or_else(denied)?,
            db.schedule(t.run_uid)
                .map_err(internal)?
                .ok_or_else(denied)?,
        )
    };
    let remote = lock(&shared.store)
        .flow_remote(t.attempt_uid)
        .map_err(internal)?;
    if let Some(remote) = remote
        && !remote.local
    {
        if let Some(name) = &remote.policy {
            match super::super::capacity_tasks::prefer_local_flow(shared, &remote.context, name) {
                Ok(true) => lock(&shared.store)
                    .select_local_flow(t.attempt_uid)
                    .map_err(internal)?,
                Ok(false) => return super::remote::launch(shared, t, remote),
                Err(why) => return Err((ErrorCode::ResourceCapacity, why.into())),
            }
        } else {
            return super::remote::launch(shared, t, remote);
        }
    }
    let dir = Path::new(&run.cwd);
    let root = poimen_config::config_root(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
    .map_err(invalid)?;
    let cfg = poimen_config::load(
        &root,
        Some(&dir.join(".poimen/config.toml")),
        shared.cfg.owner_uid,
    )
    .map_err(invalid)?
    .config;
    if !lock(&shared.store)
        .tighten_flow_admission(t.run_uid, cfg.flow.max_ready, cfg.flow.max_concurrent)
        .map_err(internal)?
    {
        return Err((
            ErrorCode::ResourceCapacity,
            "flow concurrency ceiling reached".into(),
        ));
    }
    let flow = Flow::from_json(run.flow_json.as_bytes()).map_err(invalid)?;
    let (team, snapshot) = if flow.requires_bindings() {
        let team = bindings::preflight(
            &shared.cfg.runtime_dir,
            &cfg,
            &flow,
            &root,
            dir,
            &run.workspace,
        )?;
        let hash = bindings::snapshot_id(&team)?;
        (team, hash)
    } else {
        (
            bindings::Team::default(),
            binding_hash(
                &cfg,
                &root,
                dir,
                &flow,
                &run.workspace,
                options.command.is_some(),
            )?,
        )
    };
    if team.deferred.contains_key(&t.node_id) {
        return Err((
            ErrorCode::ResourceCapacity,
            format!("{}: awaiting a scoped remote execution grant", t.node_id),
        ));
    }
    if options.plan_hash != snapshot {
        return Err((
            ErrorCode::PermissionDenied,
            "configuration, skill or account binding changed after confirmation".into(),
        ));
    }
    let mut node = flow
        .nodes
        .iter()
        .find(|n| n.id == t.node_id)
        .ok_or_else(|| invalid("node absent from immutable run snapshot"))?
        .clone();
    if flow.version == poimen_domain::flow::VERSION_V3 {
        let routes = super::relations::routes(flow.compile_relationships().map_err(invalid)?);
        super::relations::connect(&mut node, &flow.coordinator, &routes);
    }
    if flow.version == poimen_domain::flow::VERSION_V3
        && options.command.is_none()
        && let Some(bound) = team.get(&node.id)
    {
        return super::native::open(shared, t, &run, &node, &cfg, options.no_worktree, bound);
    }
    let workspace = run.workspace.parse().map_err(invalid)?;
    launch::Launch {
        shared,
        caller: super::super::capacity::Caller::Event {
            run: t.run_uid,
            ticket: t.attempt_uid,
            max_sessions: cfg.session.max_concurrent,
        },
        workspace,
        config: &cfg,
        bindings: &team,
        root: &root,
        run: &run,
        no_worktree: options.no_worktree,
        command: options.command.as_deref(),
    }
    .spawn(&node, t.replica_index, &t.agent_name)
}
