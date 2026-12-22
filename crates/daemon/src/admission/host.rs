//! Linux host and cgroup v2 measurements. Failure to measure is not free capacity.
use poimen_sdk::HostMemorySnapshot;
use std::{
    fs, io,
    path::{Component, Path},
};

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

pub(crate) fn measure() -> Option<HostMemorySnapshot> {
    let mem = fs::read_to_string("/proc/meminfo").ok()?;
    let groups = fs::read_to_string("/proc/self/cgroup").ok()?;
    let cap = match std::env::var("POIMEN_MEMORY_BUDGET_MIB") {
        Ok(value) => Some(value.parse::<u64>().ok()?.checked_mul(1 << 20)?),
        Err(std::env::VarError::NotPresent) => None,
        Err(_) => return None,
    };
    snapshot(&mem, &groups, Path::new("/sys/fs/cgroup"), cap)
}

fn snapshot(mem: &str, groups: &str, root: &Path, cap: Option<u64>) -> Option<HostMemorySnapshot> {
    let mut total = kib(mem, "MemTotal:")?;
    let mut available = kib(mem, "MemAvailable:")?.min(total);
    if let Some(group) = groups.lines().find_map(|s| s.strip_prefix("0::/")) {
        let relative = Path::new(group);
        if !relative
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
        {
            return None;
        }
        // A service may have "max" while its parent slice is constrained.
        for ancestor in relative.ancestors() {
            let path = root.join(ancestor);
            if !path.is_dir() {
                return None;
            }
            let limit = match fs::read_to_string(path.join("memory.max")) {
                Ok(s) if s.trim() == "max" => continue,
                Ok(s) => s.trim().parse::<u64>().ok()?,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => return None,
            };
            let current = fs::read_to_string(path.join("memory.current"))
                .ok()?
                .trim()
                .parse::<u64>()
                .ok()?;
            total = total.min(limit);
            available = available.min(limit.saturating_sub(current));
        }
    }
    let default = ((total as u128 * 70) / 100) as u64;
    Some(HostMemorySnapshot {
        total_bytes: total,
        available_bytes: available,
        budget_bytes: default.min(cap.unwrap_or(default)),
    })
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
        let groups = "0::/parent/child\n";
        assert!(snapshot(mem, groups, &root, None).is_none());
        fs::write(root.join("parent/memory.current"), "600000\n").unwrap();
        let measured = snapshot(mem, groups, &root, None).unwrap();
        assert_eq!(
            (
                measured.total_bytes,
                measured.budget_bytes,
                measured.available_bytes
            ),
            (1000000, 700000, 400000)
        );
        assert_eq!(
            snapshot(mem, groups, &root, Some(300000))
                .unwrap()
                .budget_bytes,
            300000
        );
        assert!(snapshot("MemTotal: 1 kB", groups, &root, None).is_none());
        assert!(snapshot(mem, "0::/../x", &root, None).is_none());
        fs::remove_dir_all(root).unwrap();
    }
}
