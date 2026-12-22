//! Linux host and cgroup v2 measurements. Failure to measure is not free capacity.
use poimen_local::cgroup::CgroupV2;
use poimen_sdk::HostMemorySnapshot;
use std::{fs, io, path::Path};

fn kib(text: &str, name: &str) -> Option<u64> {
    let mut fields = text
        .lines()
        .find_map(|line| line.strip_prefix(name))?
        .split_whitespace();
    let value = fields.next()?.parse::<u64>().ok()?;
    (fields.next() == Some("kB")).then_some(())?;
    value.checked_mul(1024)
}

pub(crate) fn rss(pid: u32) -> Option<u64> {
    kib(
        &fs::read_to_string(format!("/proc/{pid}/status")).ok()?,
        "VmRSS:",
    )
}

/// Keep known ceilings even if the remaining telemetry is incomplete.
/// Only a complete observation can drive normal admission or reclamation.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Reading {
    pub total: Option<u64>,
    pub available: Option<u64>,
    pub budget: Option<u64>,
    pub incomplete: bool,
}

impl Reading {
    pub fn snapshot(self) -> Option<HostMemorySnapshot> {
        if self.incomplete {
            return None;
        }
        Some(HostMemorySnapshot {
            total_bytes: self.total?,
            available_bytes: self.available?,
            budget_bytes: self.budget?,
        })
    }

    fn from_meminfo(mem: &str) -> Self {
        let total = kib(mem, "MemTotal:");
        let available = kib(mem, "MemAvailable:");
        let incomplete = total.is_none() || available.is_none() || available > total;
        Self {
            total,
            available,
            budget: None,
            incomplete,
        }
    }

    fn constrain(&mut self, dirs: impl Iterator<Item = impl AsRef<Path>>) {
        for dir in dirs {
            let path = dir.as_ref();
            if !path.is_dir() {
                self.incomplete = true;
                continue;
            }
            let limit = match fs::read_to_string(path.join("memory.max")) {
                Ok(s) if s.trim() == "max" => continue,
                Ok(s) => s.trim().parse::<u64>().ok(),
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => None,
            };
            let Some(limit) = limit else {
                self.incomplete = true;
                continue;
            };
            self.total = Some(limit.min(self.total.unwrap_or(limit)));
            if let Some(current) = fs::read_to_string(path.join("memory.current"))
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok())
            {
                let free = limit.saturating_sub(current);
                self.available = Some(free.min(self.available.unwrap_or(free)));
            } else {
                self.incomplete = true;
            }
        }
    }

    fn capped(mut self, cap: Option<u64>) -> Self {
        self.budget = self.total.map(|t| ((u128::from(t) * 70) / 100) as u64);
        if let Some(cap) = cap {
            self.budget = Some(cap.min(self.budget.unwrap_or(cap)));
        }
        self
    }
}

fn configured_cap(value: Result<String, std::env::VarError>) -> Result<Option<u64>, &'static str> {
    match value {
        Ok(value) => value
            .parse::<u64>()
            .ok()
            .and_then(|mib| mib.checked_mul(1 << 20))
            .map(Some)
            .ok_or("invalid memory budget"),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(_) => Err("invalid memory budget"),
    }
}

pub(super) fn read() -> Result<Reading, &'static str> {
    let cap = configured_cap(std::env::var("POIMEN_MEMORY_BUDGET_MIB"))?;
    let mut reading =
        Reading::from_meminfo(&fs::read_to_string("/proc/meminfo").unwrap_or_default());
    match CgroupV2::current_for_memory() {
        Ok(Some(group)) => reading.constrain(group.ancestors()),
        Ok(None) => {}
        Err(_) => reading.incomplete = true,
    }
    Ok(reading.capped(cap))
}

pub(crate) fn measure() -> Option<HostMemorySnapshot> {
    read().ok()?.snapshot()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nested_cgroups_constrain_both_limit_and_free_space() {
        let root = std::env::temp_dir().join(format!(
            "poimen-cgroup-test-{}-{}",
            std::process::id(),
            uuid::Uuid::now_v7()
        ));
        fs::create_dir_all(root.join("parent/child")).unwrap();
        fs::write(root.join("parent/child/memory.max"), "max\n").unwrap();
        fs::write(root.join("parent/memory.max"), "1000000\n").unwrap();
        let mem = "MemTotal: 2048 kB\nMemAvailable: 1024 kB\n";
        let read = |cap| {
            let mut reading = Reading::from_meminfo(mem);
            reading.constrain(
                [root.join("parent/child"), root.join("parent"), root.clone()].into_iter(),
            );
            reading.capped(cap)
        };
        assert!(read(None).snapshot().is_none());
        assert_eq!(read(None).budget, Some(700_000));
        fs::write(root.join("parent/memory.current"), "600000").unwrap();
        let measured = read(None).snapshot().unwrap();
        assert_eq!(
            (
                measured.total_bytes,
                measured.budget_bytes,
                measured.available_bytes
            ),
            (1000000, 700000, 400000)
        );
        assert_eq!(read(Some(300000)).snapshot().unwrap().budget_bytes, 300000);
        fs::write(root.join("memory.max"), "900000").unwrap();
        fs::write(root.join("memory.current"), "950000").unwrap();
        assert_eq!(read(None).snapshot().unwrap().available_bytes, 0);
        assert!(
            Reading::from_meminfo("MemTotal: 1 kB")
                .capped(None)
                .snapshot()
                .is_none()
        );
        assert!(configured_cap(Ok("invalid".into())).is_err());
        assert!(configured_cap(Ok(u64::MAX.to_string())).is_err());
        assert_eq!(configured_cap(Ok("0".into())), Ok(Some(0)));
        fs::remove_dir_all(root).unwrap();
    }
}
