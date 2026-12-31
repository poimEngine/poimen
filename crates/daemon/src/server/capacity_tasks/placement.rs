use super::*;
use poimen_config::{AutonomyOutcome, AutonomyRequest, PolicyViolation};
use poimen_domain::placement::{MAX_TELEMETRY_AGE_SECS, rank_key};

pub(super) fn policy_block(
    cfg: &poimen_config::Config,
    job: &Job,
    host: &str,
    active: u32,
) -> Option<&'static str> {
    let spec = &job.spec;
    let Some(policy) = cfg.autonomy.get(&spec.policy) else {
        return Some("approval_required");
    };
    if !policy.enabled {
        return Some("policy_disabled");
    }
    if policy.pressure.is_none() {
        return Some("manual_mode");
    }
    let request = AutonomyRequest {
        host: host.into(),
        is_local: host == "local",
        provider: spec.requirements.provider.clone(),
        transfer_bytes: spec.prompt.len() as u64,
        contains_secrets: spec.prompt.lines().any(|line| {
            let line = line.to_ascii_lowercase();
            [
                "private key-----",
                "password=",
                "api_key=",
                "authorization: bearer ",
                "token=",
            ]
            .iter()
            .any(|s| line.contains(s))
        }),
        estimated_duration_secs: spec.duration_secs,
        estimated_cost_cents: None,
        active_concurrent: active,
    };
    match poimen_config::evaluate_autonomy(policy, &request).outcome {
        AutonomyOutcome::Authorized => None,
        AutonomyOutcome::BlockedDisabled => Some("policy_disabled"),
        AutonomyOutcome::BlockedSecrets => Some("secrets_blocked"),
        AutonomyOutcome::AwaitingAuthorization { violations } => Some(match violations.first() {
            Some(PolicyViolation::ConcurrencyLimitReached { .. }) => "policy_slots_full",
            Some(PolicyViolation::UnknownMandatoryCost { .. }) => "cost_unknown",
            Some(PolicyViolation::HostNotAllowed { .. }) => "host_not_allowed",
            Some(PolicyViolation::ProviderNotAllowed { .. }) => "provider_not_allowed",
            Some(PolicyViolation::TransferLimitExceeded { .. }) => "transfer_limit",
            Some(PolicyViolation::DurationLimitExceeded { .. }) => "duration_limit",
            _ => "approval_required",
        }),
    }
}

fn exclusion(
    report: &CapacityReport,
    req: &poimen_protocol::capacity::Requirements,
    memory_mib: u64,
) -> Option<&'static str> {
    match report.age_ms {
        None => return Some("unknown_sample"),
        Some(age) if age > MAX_TELEMETRY_AGE_SECS * 1000 => return Some("stale_sample"),
        _ => {}
    }
    if report.version != VERSION {
        return Some("unsupported_version");
    }
    if report.slots == 0 {
        return Some("slots_full");
    }
    if report.provider != Some(true) {
        return Some("provider_unavailable");
    }
    for (required, capability, why) in [
        (req.cpu_millis.is_some(), report.cpu, "cpu_unavailable"),
        (req.disk_bytes.is_some(), report.disk, "disk_unavailable"),
        (req.gpu, report.gpu, "gpu_unavailable"),
    ] {
        if required && capability != Some(true) {
            return Some(why);
        }
    }
    match report.usable_bytes {
        None => Some("unknown_memory"),
        Some(free) if free < (memory_mib << 20) => Some("insufficient_margin"),
        _ => None,
    }
}

fn query(
    shared: &Shared,
    id: &str,
    requirements: &poimen_protocol::capacity::Requirements,
) -> Result<CapacityReport, &'static str> {
    let mut stream = delegation::open_peer(shared, id).map_err(|_| "offline")?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(1200)));
    write_frame(
        &mut stream,
        &DelegationRequest::Capacity {
            version: VERSION,
            requirements: requirements.clone(),
        },
    )
    .map_err(|_| "offline")?;
    match read_frame::<_, DelegationReply>(&mut stream) {
        Ok(DelegationReply::Capacity { report }) => Ok(report),
        Ok(DelegationReply::Refused { code, .. }) => Err(match code.as_str() {
            "zero_quota" | "forbidden" => "permission_required",
            "refresh_limited" => "refresh_limited",
            "capacity_wait" => "capacity_wait",
            _ => "unsupported_or_unknown",
        }),
        _ => Err("unsupported_or_unknown"),
    }
}

pub(super) fn rank(decision: &mut PlacementDecision, spec: &TaskSpec) {
    let mut best = None;
    for c in &mut decision.candidates {
        let Some(r) = &c.report else { continue };
        c.margin_bytes = r
            .usable_bytes
            .map(|n| n.min(i64::MAX as u64) as i64 - decision.demand_bytes as i64);
        if c.exclusion.is_none() {
            c.exclusion = exclusion(r, &spec.requirements, spec.memory_mib).map(Into::into);
        }
        if c.machine == "local" && decision.pressure == Some(true) && c.exclusion.is_none() {
            c.exclusion = Some("local_pressure".into())
        }
        if c.exclusion.is_some() {
            continue;
        }
        let key = (
            c.machine != "local",
            rank_key(
                c.margin_bytes.unwrap() as u64,
                r.active_sessions,
                &c.machine,
            ),
        );
        best = Some(best.map_or(key, |old| std::cmp::min(key, old)));
    }
    decision.selected = best.map(|(_, (_, _, id))| id.into())
}

pub(super) fn decide(shared: &Shared, job: &mut Job) -> io::Result<()> {
    let Some(cfg) = report::config(shared) else {
        return finish(job, TaskState::ApprovalRequired, "cannot load user policy");
    };
    let spec = &job.spec;
    let sample = report::Sample::read(shared);
    let (mut local, pressure, active) = {
        let store = lock(&shared.store);
        let pressure = match (
            cfg.autonomy.get(&spec.policy).and_then(|p| p.pressure),
            sample.total,
            sample.available,
        ) {
            (Some(p), Some(total), Some(available)) => {
                store.pressure(&spec.policy, total, available, p)?
            }
            _ => None,
        };
        (
            sample
                .report(
                    &store,
                    "local",
                    Some(report::provider(&cfg, &spec.requirements)),
                )
                .map_err(|_| io::Error::other("local report"))?,
            pressure,
            store.active_capacity(&spec.policy, job.task.request_id)?,
        )
    };
    (local.cpu, local.disk) = report::capabilities(shared, &spec.requirements);
    let mut decision = PlacementDecision {
        demand_bytes: spec.memory_mib << 20,
        pressure,
        selected: None,
        candidates: vec![Candidate {
            machine: "local".into(),
            report: Some(local),
            margin_bytes: None,
            exclusion: policy_block(&cfg, job, "local", active).map(Into::into),
        }],
    };
    let started = Instant::now();
    if let Some(net) = shared.netd.get()
        && let Ok(ResponseBody::MeshFleet { mut rows }) =
            net.call(RequestBody::MeshFleet, Duration::from_secs(2))
    {
        rows.sort_by(|a, b| a.id.cmp(&b.id));
        for row in rows
            .into_iter()
            .filter(|r| crate::valid_peer(&r.id))
            .take(MAX_PEERS)
        {
            let mut c = Candidate {
                machine: row.id,
                report: None,
                margin_bytes: None,
                exclusion: None,
            };
            if let Some(reason) = policy_block(&cfg, job, &c.machine, active) {
                c.exclusion = Some(reason.into())
            } else if row.state != "online" {
                c.exclusion = Some("offline".into())
            } else if started.elapsed() >= Duration::from_secs(5) {
                c.exclusion = Some("refresh_limited".into())
            } else {
                match query(shared, &c.machine, &spec.requirements) {
                    Ok(r) => c.report = Some(r),
                    Err(reason) => c.exclusion = Some(reason.into()),
                }
            }
            decision.candidates.push(c);
        }
    }
    // Age from before the first RPC. No wall-clock synchronization with a peer is assumed.
    for row in &mut decision.candidates {
        if let Some(age) = row.report.as_mut().and_then(|r| r.age_ms.as_mut()) {
            *age = age.saturating_add(started.elapsed().as_millis() as u64)
        }
    }
    rank(&mut decision, spec);
    job.task.decision = decision;
    let reasons = || {
        job.task
            .decision
            .candidates
            .iter()
            .filter_map(|c| c.exclusion.as_deref())
    };
    let (state, reason) = if job.task.decision.selected.is_some() {
        (TaskState::Waiting, "eligible for reservation")
    } else if reasons().any(|r| {
        matches!(
            r,
            "slots_full"
                | "insufficient_margin"
                | "policy_slots_full"
                | "unknown_sample"
                | "unknown_memory"
                | "stale_sample"
                | "offline"
                | "capacity_wait"
                | "refresh_limited"
                | "unsupported_or_unknown"
        )
    }) {
        (
            TaskState::Waiting,
            "waiting for capacity or fresh measurements",
        )
    } else if reasons().any(|r| matches!(r, "policy_disabled" | "secrets_blocked")) {
        (TaskState::Denied, "denied by user policy")
    } else if reasons().any(|r| {
        matches!(
            r,
            "approval_required"
                | "permission_required"
                | "manual_mode"
                | "cost_unknown"
                | "transfer_limit"
                | "provider_not_allowed"
                | "duration_limit"
        )
    }) {
        (
            TaskState::ApprovalRequired,
            "check user policy and destination quota",
        )
    } else {
        (TaskState::Waiting, "no eligible destination online")
    };
    finish(job, state, reason)
}

pub(in crate::server) fn scoped_peer_available(
    shared: &Shared,
    peer: &str,
    provider: &str,
    role: &str,
) -> Result<(), &'static str> {
    let req = poimen_protocol::capacity::Requirements {
        provider: provider.to_owned(),
        role: role.to_owned(),
        cpu_millis: None,
        disk_bytes: None,
        gpu: false,
    };
    let report = query(shared, peer, &req)?;
    match exclusion(
        &report,
        &req,
        poimen_protocol::delegation::DEFAULT_REMOTE_MEMORY_MIB,
    ) {
        None => Ok(()),
        Some(reason) => Err(reason),
    }
}

pub(in crate::server) fn prefer_local_flow(
    shared: &Shared,
    context: &poimen_protocol::v2::context::Scope,
    name: &str,
) -> Result<bool, &'static str> {
    let cfg = report::config(shared).ok_or("invalid placement policy")?;
    let rule = cfg
        .autonomy
        .get(name)
        .filter(|r| r.enabled)
        .ok_or("placement policy disabled")?;
    let latch = rule
        .pressure
        .ok_or("placement policy has no pressure thresholds")?;
    let sample = report::Sample::read(shared);
    let req = poimen_protocol::capacity::Requirements {
        provider: context.provider.clone(),
        role: context.role.clone(),
        cpu_millis: None,
        disk_bytes: None,
        gpu: false,
    };
    let db = lock(&shared.store);
    let pressure = sample
        .total
        .zip(sample.available)
        .and_then(|(total, available)| db.pressure(name, total, available, latch).ok().flatten());
    let local = sample
        .report(&db, "local", Some(report::provider(&cfg, &req)))
        .ok();
    let (transfer_bytes, contains_secrets, active_concurrent) = db
        .flow_policy_inputs(context.attempt, name)
        .map_err(|_| "invalid placement inputs")?;
    drop(db);
    let root = poimen_config::config_root(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
    .map_err(|_| "invalid configuration")?;
    let account =
        poimen_config::accounts::resolve(&root, &context.provider, None, Some(&context.workspace))
            .ok()
            .flatten();
    if pressure == Some(false)
        && account.is_some()
        && local.is_some_and(|r| {
            exclusion(
                &r,
                &req,
                poimen_protocol::delegation::DEFAULT_REMOTE_MEMORY_MIB,
            )
            .is_none()
        })
    {
        return Ok(true);
    }
    let request = poimen_config::AutonomyRequest {
        host: context.machine.clone(),
        is_local: false,
        provider: context.provider.clone(),
        transfer_bytes,
        contains_secrets,
        estimated_duration_secs: (context.expires_ms.saturating_sub(now()).max(0) as u64)
            .div_ceil(1000),
        estimated_cost_cents: None,
        active_concurrent,
    };
    if poimen_config::evaluate_autonomy(rule, &request).outcome
        != poimen_config::AutonomyOutcome::Authorized
    {
        return Err("remote placement exceeds the authorized policy");
    }
    Ok(false)
}
