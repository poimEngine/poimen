//! Survey outside locks. Recheck the registry and debit all unconsumed preparations
//! under the same store lock as the final quota check.
use super::*;
use poimen_domain::placement::WORKER_HOST_HEADROOM_BYTES;
use poimen_protocol::MachineMemory;

pub(super) fn config(shared: &Shared) -> Option<poimen_config::Config> {
    let root = poimen_config::config_root(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
    .ok()?;
    Some(
        poimen_config::load(&root, None, shared.cfg.owner_uid)
            .ok()?
            .config,
    )
}

pub(super) fn provider(cfg: &poimen_config::Config, req: &Requirements) -> bool {
    cfg.roles.get(&req.role).is_some_and(|role| {
        cfg.vendors
            .get(&req.provider)
            .is_some_and(|v| v.available())
            && crate::adapters::Plan::check(cfg, role, &req.provider, false)
                .is_ok_and(|p| p.injects_instructions())
    })
}

fn usable(m: &MachineMemory) -> Option<u64> {
    let budget = m.budget_bytes?;
    let worker = (u128::from(budget) * 85 / 100) as u64;
    let used = budget.saturating_sub(m.budget_left_bytes?);
    Some(
        worker.saturating_sub(used).min(
            m.available_left_bytes?
                .saturating_sub(WORKER_HOST_HEADROOM_BYTES),
        ),
    )
}

pub(in crate::server) struct Sample {
    pub targets: Vec<crate::admission::Candidate>,
    pub free: Option<u64>,
    pub total: Option<u64>,
    pub available: Option<u64>,
    pub started: Instant,
}

impl Sample {
    pub(in crate::server) fn read(shared: &Shared) -> Self {
        let started = Instant::now();
        let targets = lock(&shared.registry).admission_targets();
        let plugins = lock(&shared.plugins.pids).clone();
        let (m, _) =
            crate::admission::survey(&targets, &plugins, started + Duration::from_millis(750));
        Self {
            targets,
            free: usable(&m),
            total: m.total_bytes,
            available: m.available_bytes,
            started,
        }
    }

    pub(in crate::server) fn remaining(&self, store: &Store) -> Option<u64> {
        Some(self.free?.saturating_sub(store.held_capacity(now()).ok()?))
    }

    pub(super) fn report(
        &self,
        db: &Store,
        peer: &str,
        provider: Option<bool>,
    ) -> Result<CapacityReport, delegation::QuotaError> {
        let (grant, slots, active) = delegation::remaining_quota(db, peer, None)?;
        Ok(CapacityReport {
            version: VERSION,
            usable_bytes: self.remaining(db).map(|n| n.min(grant)),
            slots,
            active_sessions: if peer == "local" {
                self.targets.len() as u32
            } else {
                active
            },
            age_ms: Some(self.started.elapsed().as_millis() as u64),
            provider,
            cpu: None,
            disk: None,
            gpu: None,
        })
    }
}

pub(in crate::server) fn answer(
    shared: &Shared,
    peer: &str,
    req: &Requirements,
) -> DelegationReply {
    if !crate::valid_peer(peer) || !matches!(lock(&shared.store).peer_quota(peer), Ok(Some(_))) {
        return refused("zero_quota");
    }
    {
        let mut seen = lock(&shared.capacity_refresh);
        seen.retain(|_, t| t.elapsed() < Duration::from_secs(1));
        if seen.contains_key(peer) || seen.len() >= 64 {
            return refused("refresh_limited");
        }
        seen.insert(peer.to_owned(), Instant::now());
    }
    delegation::refresh_holders(shared, peer);
    let available = config(shared).map(|c| provider(&c, req));
    let (cpu, disk) = capabilities(shared, req);
    let sample = Sample::read(shared);
    let reg = lock(&shared.registry);
    if reg.admission_targets() != sample.targets {
        return refused("capacity_wait");
    }
    match sample.report(&lock(&shared.store), peer, available) {
        Ok(mut report) => {
            report.cpu = cpu;
            report.disk = disk;
            DelegationReply::Capacity { report }
        }
        Err((code, _)) => refused(code),
    }
}

fn refused(code: &str) -> DelegationReply {
    DelegationReply::Refused {
        code: code.into(),
        message: "capacity unavailable".into(),
    }
}

/// Only expose pass/fail for the requested threshold. No device inventory.
pub(in crate::server) fn capabilities(
    shared: &Shared,
    req: &Requirements,
) -> (Option<bool>, Option<bool>) {
    let cpu = req.cpu_millis.and_then(|needed| {
        let limit = u64::try_from(thread::available_parallelism().ok()?.get())
            .ok()?
            .saturating_mul(1000);
        #[cfg(target_os = "linux")]
        let limit = if let Some(group) = poimen_local::cgroup::CgroupV2::current().ok()? {
            let mut limit = limit;
            for dir in group.ancestors() {
                let value = match std::fs::read_to_string(dir.join("cpu.max")) {
                    Ok(text) => text,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    Err(_) => return None,
                };
                let mut parts = value.split_whitespace();
                let quota = parts.next()?;
                if quota == "max" {
                    continue;
                }
                limit = limit.min(
                    quota
                        .parse::<u64>()
                        .ok()?
                        .checked_mul(1000)?
                        .checked_div(parts.next()?.parse().ok()?)?,
                );
            }
            limit
        } else {
            limit
        };
        Some(limit >= u64::from(needed))
    });
    let disk = req.disk_bytes.and_then(|needed| {
        Some(poimen_local::process::filesystem_available(&shared.cfg.runtime_dir)? >= needed)
    });
    (cpu, disk)
}
