//! The destination pulls via a fresh authenticated delegation stream. The
//! origin checks the full scope even for a cache hit or a resumed block.
use super::*;
use crate::artifacts::{ArtifactError, ArtifactStager, manifest_digest};
use crate::store::context::{self as storage, Outcome};
use poimen_protocol::v2::{
    artifacts::{ArtifactKind, ArtifactManifest},
    context::{Context, MAX_BYTES, Manifest, Scope as Grant},
};

fn local_source(shared: &Shared, s: &Grant) -> bool {
    local_machine_id(shared).as_str() == s.origin
        && s.workspace.parse::<WorkspaceId>().is_ok_and(|workspace| {
            lock(&shared.registry)
                .topology
                .workspaces()
                .contains_key(&workspace)
        })
}

pub(super) fn read(
    shared: &Shared,
    peer: &str,
    s: &Grant,
    path: Option<String>,
    offset: u64,
) -> DelegationReply {
    let active = local_source(shared, s);
    let db = lock(&shared.store);
    let reply = match path {
        _ if !active => Err("forbidden"),
        Some(path) => db
            .context_block(peer, s, &path, offset)
            .map(|chunk| DelegationReply::ContextBlock { chunk }),
        None => db
            .authorized_context(peer, s)
            .map(|m| DelegationReply::ContextManifest {
                manifest: Box::new(m),
            }),
    };
    let decision = if reply.is_ok() { "allowed" } else { "denied" };
    if db.context_audit(peer, s.attempt, decision).is_err() {
        return refused("internal", "audit unavailable");
    }
    reply.unwrap_or_else(|code| refused(code, "context unavailable"))
}

pub(super) fn check(shared: &Shared, peer: &str, s: &Grant, path: Option<&str>) -> DelegationReply {
    let active = local_source(shared, s);
    let db = lock(&shared.store);
    let allowed = active && db.check_context(peer, s, path).is_ok();
    if db
        .context_audit(peer, s.attempt, if allowed { "checked" } else { "denied" })
        .is_ok()
        && allowed
    {
        DelegationReply::ContextDone
    } else {
        refused("forbidden", "context unavailable")
    }
}

fn check_origin(shared: &Shared, s: &Grant, path: Option<String>) -> Outcome<()> {
    match call_peer(
        shared,
        &s.origin,
        &DelegationRequest::ContextCheck {
            scope: Box::new(s.clone()),
            path,
        },
    ) {
        Ok(DelegationReply::ContextDone) => Ok(()),
        Err(_) => Err("origin_unavailable"),
        _ => Err("forbidden"),
    }
}

pub(super) fn revoke(shared: &Shared, peer: &str, s: &Grant) -> DelegationReply {
    let mut store = lock(&shared.store);
    if store
        .invalidate_context(peer, s)
        .and_then(|_| store.clean_context(&shared.cfg.runtime_dir, now_epoch_ms()))
        .is_err()
    {
        return refused("forbidden", "cannot revoke context");
    }
    DelegationReply::ContextDone
}

fn request(
    shared: &Shared,
    s: &Grant,
    path: Option<String>,
    offset: u64,
) -> Outcome<DelegationReply> {
    let req = DelegationRequest::ContextRead {
        scope: Box::new(s.clone()),
        path,
        offset,
    };
    call_peer(shared, &s.origin, &req)
        .or_else(|_| call_peer(shared, &s.origin, &req))
        .map_err(|_| "origin_unavailable")
}

fn live_manifest(shared: &Shared, s: &Grant) -> Outcome<Manifest> {
    let DelegationReply::ContextManifest { manifest } = request(shared, s, None, 0)? else {
        return Err("forbidden");
    };
    storage::validate(s, &manifest, now_epoch_ms())?;
    Ok(*manifest)
}

fn destination(shared: &Shared, peer: &str, s: &Grant) -> Outcome<()> {
    if s.origin != peer || local_machine_id(shared).as_str() != s.machine {
        return Err("forbidden");
    }
    Ok(())
}

pub(super) fn extend(shared: &Shared, peer: &str, s: &Grant, path: &str) -> DelegationReply {
    if !matches!(lock(&shared.store).remote_attempt_for_assignment(peer,s.assignment),
        Ok(Some(a)) if a.attempt_uid==s.attempt && a.phase==RemoteAttemptPhase::Running)
    {
        return refused("forbidden", "attempt is not running");
    }
    match stage(shared, peer, s, Some(path)) {
        Ok(_) => DelegationReply::ContextDone,
        Err((code, _)) => refused(code, "cannot fetch reference"),
    }
}

fn materialize(shared: &Shared, s: &Grant, m: &Manifest, extra: Option<&str>) -> Outcome<PathBuf> {
    let entries: Vec<_> = m
        .entries
        .iter()
        .filter(|e| match extra {
            None => !m.deferred.contains(&e.path),
            Some(path) => path == e.path && m.deferred.contains(&e.path),
        })
        .cloned()
        .collect();
    if entries.is_empty() {
        return Err("forbidden");
    }
    let manifest = ArtifactManifest {
        artifact_uid: s.attempt,
        producer: s.origin.clone(),
        run_uid: s.assignment,
        attempt_uid: s.attempt,
        input_revision: s.manifest_sha256.clone(),
        size: entries.iter().map(|e| e.size).sum(),
        sha256: manifest_digest(&entries),
        kind: ArtifactKind::Input,
        target: s.machine.clone(),
        expires_at: s.expires_ms,
        entries,
    };
    let base = Store::context_dir(&shared.cfg.runtime_dir, s.attempt);
    let folder = match extra {
        None => "initial".to_owned(),
        Some(path) => format!(
            "extra-{}",
            crate::store::results::sha256_hex(path.as_bytes())
        ),
    };
    let db = lock(&shared.store);
    db.check_lease(s)?;
    let mut stager = ArtifactStager::new(base.join(folder), &s.machine, MAX_BYTES as u64 + 65536)
        .map_err(|e| e.code())?;
    let workspace = stager
        .fetch_and_stage(
            &manifest,
            now_epoch_ms(),
            &BTreeMap::new(),
            |path, offset, _| {
                let e = manifest
                    .entries
                    .iter()
                    .find(|e| e.path == path)
                    .ok_or(ArtifactError::NotFound)?;
                let bytes = db
                    .cached_input(s, m, e)
                    .map_err(|_| ArtifactError::Forbidden)?
                    .ok_or(ArtifactError::NotFound)?;
                storage::chunk(s.attempt, path, offset, &bytes)
                    .map_err(|_| ArtifactError::Forbidden)
            },
        )
        .map_err(|e| e.code())?;
    db.check_lease(s)?;
    Ok(workspace.attempt_dir)
}

fn pull(
    shared: &Shared,
    s: &Grant,
    m: &Manifest,
    e: &poimen_protocol::v2::artifacts::ArtifactEntry,
) -> Outcome<()> {
    loop {
        let offset = {
            let db = lock(&shared.store);
            if db.cached_input(s, m, e)?.is_some() {
                return Ok(());
            }
            db.context_offset(s, e)?
        };
        let DelegationReply::ContextBlock { chunk } =
            request(shared, s, Some(e.path.clone()), offset)?
        else {
            return Err("forbidden");
        };
        lock(&shared.store).receive_context(s, e, chunk)?;
    }
}

pub(super) fn stage(
    shared: &Shared,
    peer: &str,
    s: &Grant,
    extra: Option<&str>,
) -> Result<PathBuf, (&'static str, String)> {
    let mut missing = "manifest".to_owned();
    let mut run = || -> Outcome<PathBuf> {
        destination(shared, peer, s)?;
        let m = live_manifest(shared, s)?;
        if let Some(path) = extra
            && !m.deferred.iter().any(|p| p == path)
        {
            return Err("forbidden");
        }
        lock(&shared.store).reserve_context(s, &m)?;
        if let Some(path) = extra {
            check_origin(shared, s, Some(path.into()))?;
            lock(&shared.store).allow_deferred(s, path)?;
        }
        for e in &m.entries {
            if extra.map_or_else(|| !m.deferred.contains(&e.path), |p| p == e.path) {
                missing = e.path.clone();
                pull(shared, s, &m, e)?;
            }
        }
        live_manifest(shared, s)?;
        materialize(shared, s, &m, extra)
    };
    run().map_err(|code| (code, missing))
}

pub(super) fn ready(shared: &Shared, s: &Grant) -> bool {
    // Verify the seal again after the permit. A partial or altered directory
    // cannot become a launch input while the worker waits for the origin.
    live_manifest(shared, s)
        .and_then(|m| {
            let entries: Vec<_> = m
                .entries
                .into_iter()
                .filter(|e| !m.deferred.contains(&e.path))
                .collect();
            let db = lock(&shared.store);
            db.check_lease(s)?;
            let dir = Store::context_dir(&shared.cfg.runtime_dir, s.attempt).join("initial");
            let stager = ArtifactStager::new(dir, &s.machine, MAX_BYTES as u64 + 65536)
                .map_err(|e| e.code())?;
            if !stager
                .verify_existing(s.attempt, &s.manifest_sha256, &manifest_digest(&entries))
                .map_err(|e| e.code())?
            {
                return Err("missing_reference");
            }
            db.check_lease(s)
        })
        .is_ok()
}

pub(in crate::server) fn fetch(shared: &Shared, c: &Context, path: String) -> Outcome<()> {
    let s = &c.scope;
    lock(&shared.store).enable_context(s, &path)?;
    match call_peer(
        shared,
        &s.machine,
        &DelegationRequest::ContextFetch {
            scope: Box::new(s.clone()),
            path,
        },
    ) {
        Ok(DelegationReply::ContextDone) => Ok(()),
        _ => Err("context_fetch_failed"),
    }
}

pub(in crate::server) fn collect(shared: &Shared, s: &Grant) -> Outcome<()> {
    let owner = {
        let registry = lock(&shared.registry);
        let workspace = s.workspace.parse().map_err(|_| "forbidden")?;
        if !registry.topology.workspaces().contains_key(&workspace) {
            return Err("forbidden");
        }
        registry.topology.machine().clone()
    };
    let status = mcp::context_status(shared, s);
    let record = {
        let db = lock(&shared.store);
        let claim = db
            .assignment_claim_record(s.assignment)
            .map_err(|_| "internal")?
            .ok_or("not_found")?;
        if claim.phase.as_str() != "closed" || db.context(s.attempt)?.result.is_some() {
            return status;
        }
        db.thread(s.thread).map_err(|e| e.code())?
    };
    let stop = AtomicBool::new(false);
    let git = crate::git::Call {
        service: &shared.git,
        stop: crate::git::Stop::Flag(&stop),
        until: std::time::Instant::now() + Duration::from_secs(5),
    };
    let base = git.context_base(&record.cwd, &[]).ok();
    let changed = lock(&shared.store)
        .context_notice(&owner, s, base.as_ref(), shared.threads_quota)
        .map_err(|e| e.code())?;
    if changed {
        shared.control.signal();
    }
    Ok(())
}

pub(in crate::server) fn start(weak: Weak<Shared>) -> io::Result<()> {
    // Local expiry does not wait for any network call. A disconnected peer's
    // lease is rechecked on every use and on the next successful sweep.
    if let Some(shared) = weak.upgrade() {
        let pending = lock(&shared.store)
            .cancelled_library_holders()
            .map_err(io::Error::other)?;
        if !pending.is_empty() {
            thread::Builder::new().spawn(move || {
                for (peer, assignment, attempt, fence) in pending {
                    handle_cancel(
                        &shared,
                        &peer,
                        assignment,
                        attempt,
                        fence,
                        "recovered cancellation",
                    );
                }
            })?;
        }
    }
    let cleanup = weak.clone();
    thread::Builder::new().spawn(move || {
        loop {
            {
                let Some(shared) = cleanup.upgrade() else {
                    break;
                };
                let _ = lock(&shared.store).clean_context(&shared.cfg.runtime_dir, now_epoch_ms());
            }
            thread::sleep(Duration::from_secs(1));
        }
    })?;
    if weak
        .upgrade()
        .is_none_or(|shared| shared.netd.get().is_none())
    {
        return Ok(());
    }
    // Separate bounded lanes for remote I/O. Neither a lost result reply
    // nor an offline origin can occupy both slots for the same peer.
    use storage::Poll;
    for poll in [Poll::Result, Poll::Lease] {
        for _ in 0..2 {
            let weak = weak.clone();
            thread::Builder::new().spawn(move || {
                loop {
                    thread::sleep(Duration::from_millis(500));
                    let Some(shared) = weak.upgrade() else { break };
                    let next = lock(&shared.store).next_context_poll(poll, now_epoch_ms());
                    let Ok(Some(s)) = next else { continue };
                    let ok = match poll {
                        Poll::Result => collect(&shared, &s).is_ok(),
                        Poll::Lease => match check_origin(&shared, &s, None) {
                            Err("forbidden") => matches!(
                                revoke(&shared, &s.origin, &s),
                                DelegationReply::ContextDone
                            ),
                            other => other.is_ok(),
                        },
                    };
                    let _ = lock(&shared.store).finish_context_poll(poll, &s, ok, now_epoch_ms());
                }
            })?;
        }
    }
    Ok(())
}
