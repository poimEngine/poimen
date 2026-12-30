//! Map this process's unified hierarchy into its mount namespace.
use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStringExt;
use std::path::{Component, Path, PathBuf};

#[derive(Debug)]
pub struct CgroupV2 {
    mount: PathBuf,
    dir: PathBuf,
}

impl CgroupV2 {
    pub fn current() -> io::Result<Option<Self>> {
        let groups = fs::read("/proc/self/cgroup")?;
        let mounts = fs::read("/proc/self/mountinfo")?;
        resolve(&groups, &mounts)
    }

    /// A v1 memory controller can constrain a process even when v2 is mounted.
    /// Keep process tracking on v2 but do not assume RAM is unconstrained.
    pub fn current_for_memory() -> io::Result<Option<Self>> {
        if cfg!(target_os = "macos") {
            return Ok(None); // There are no cgroups to constrain it.
        }
        let groups = fs::read("/proc/self/cgroup")?;
        if legacy_memory(&groups) {
            return Err(io::Error::other("memory controller on cgroup v1"));
        }
        resolve(&groups, &fs::read("/proc/self/mountinfo")?)
    }

    pub fn directory(&self) -> &Path {
        &self.dir
    }

    /// The mount point itself can be a constrained subtree. Never inspect its parent.
    pub fn ancestors(&self) -> impl Iterator<Item = &Path> {
        self.dir
            .ancestors()
            .take_while(|dir| dir.starts_with(&self.mount))
    }
}

fn legacy_memory(groups: &[u8]) -> bool {
    groups.split(|b| *b == b'\n').any(|line| {
        line.splitn(3, |b| *b == b':')
            .nth(1)
            .is_some_and(|controllers| controllers.split(|b| *b == b',').any(|c| c == b"memory"))
    })
}

fn absolute(bytes: Vec<u8>) -> io::Result<PathBuf> {
    let path = PathBuf::from(OsString::from_vec(bytes));
    if !path.is_absolute() || path.components().any(|part| part == Component::ParentDir) {
        return Err(io::Error::other("invalid cgroup path"));
    }
    Ok(path)
}

// mountinfo encodes tabs, spaces, newlines and backslashes as octal escapes.
// cgroup membership itself is a raw path, not a mountinfo field.
fn decode(mut field: &[u8]) -> io::Result<PathBuf> {
    let mut bytes = Vec::with_capacity(field.len());
    while let Some((&ch, tail)) = field.split_first() {
        field = tail;
        if ch != b'\\' {
            bytes.push(ch);
            continue;
        }
        bytes.push(match field.get(..3) {
            Some(b"040") => b' ',
            Some(b"011") => b'\t',
            Some(b"012") => b'\n',
            Some(b"134") => b'\\',
            _ => return Err(io::Error::other("bad mountinfo escape")),
        });
        field = &field[3..];
    }
    absolute(bytes)
}

fn resolve(groups: &[u8], mounts: &[u8]) -> io::Result<Option<CgroupV2>> {
    let Some(raw) = groups
        .split(|b| *b == b'\n')
        .find_map(|line| line.strip_prefix(b"0::"))
    else {
        return Ok(None);
    };
    let member = absolute(raw.to_vec())?;
    let mut best: Option<(usize, CgroupV2)> = None;
    for line in mounts.split(|b| *b == b'\n') {
        let Some(sep) = line.windows(3).position(|s| s == b" - ") else {
            continue;
        };
        let left = &line[..sep];
        let right = &line[sep + 3..];
        if right.split(|b| *b == b' ').next() != Some(b"cgroup2") {
            continue;
        }
        let mut fields = left.split(|b| *b == b' ');
        let id = fields.next().unwrap_or_default();
        let raw_root = fields.nth(2).unwrap_or_default();
        let raw_mount = fields.next().unwrap_or_default();
        // The kernel reports the covered mount and its overmount at the same path.
        if mounts.split(|b| *b == b'\n').any(|other| {
            let mut child = other.split(|b| *b == b' ');
            child.nth(1) == Some(id) && child.nth(2) == Some(raw_mount)
        }) {
            continue;
        }
        if raw_root == b"/.." || raw_root.starts_with(b"/../") {
            continue;
        }
        let root = decode(raw_root)?;
        let Ok(relative) = member.strip_prefix(&root) else {
            continue;
        };
        let mount = decode(raw_mount)?;
        let dir = mount.join(relative);
        // Prefer a complete view over a bind mount hiding tighter ancestors.
        if root == Path::new("/") {
            return Ok(Some(CgroupV2 { mount, dir }));
        }
        let depth = root.components().count();
        if best
            .as_ref()
            .is_none_or(|(best_depth, _)| depth < *best_depth)
        {
            best = Some((depth, CgroupV2 { mount, dir }));
        }
    }
    best.map(|(_, cg)| Some(cg))
        .ok_or_else(|| io::Error::other("unified hierarchy is not visible"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hybrid_subtree_uses_decoded_mount_and_stops_at_its_root() {
        let mount = b"10 2 0:7 / /sys/fs/cgroup rw - tmpfs tmpfs rw\n11 2 0:8 /user\\040slice /run/cg\\040v2 rw shared:1 - cgroup2 none rw\n";
        let cg = resolve(b"4:cpu:/old\n0::/user slice/gnome/term\n", mount)
            .unwrap()
            .unwrap();
        assert_eq!(cg.directory(), Path::new("/run/cg v2/gnome/term"));
        assert_eq!(
            cg.ancestors().collect::<Vec<_>>(),
            [
                Path::new("/run/cg v2/gnome/term"),
                Path::new("/run/cg v2/gnome"),
                Path::new("/run/cg v2")
            ]
        );
        assert!(resolve(b"0::/user slice-other/a", mount).is_err());
        assert!(resolve(b"0::/user slice/../elsewhere", mount).is_err());
        assert!(resolve(b"1:cpu:/work", mount).unwrap().is_none());
    }

    #[test]
    fn hybrid_controller_does_not_confuse_paths_with_controller_names() {
        assert!(legacy_memory(b"3:cpu,memory:/work\n0::/work\n"));
        assert!(!legacy_memory(b"3:cpu:/memory\n0::/memory\n"));
    }

    #[test]
    fn root_membership_and_nonstandard_mount() {
        let mount = b"11 2 0:8 / /run/unified rw - cgroup2 cgroup rw";
        let cg = resolve(b"0::/\n", mount).unwrap().unwrap();
        assert_eq!(
            cg.ancestors().collect::<Vec<_>>(),
            [Path::new("/run/unified")]
        );
        assert!(resolve(b"0::/missing", b"").is_err());
    }

    #[test]
    fn resolves_only_the_visible_cgroup_mount_in_a_private_namespace() {
        let covered = "1014 1012 0:22 /../../.. /sys/fs/cgroup rw - cgroup2 cgroup2 rw";
        let visible = "1114 1014 0:22 / /sys/fs/cgroup rw - cgroup2 cgroup2 rw";
        for mounts in [
            format!("{covered}\n{visible}"),
            format!("{visible}\n{covered}"),
        ] {
            let group = resolve(b"0::/worker", mounts.as_bytes()).unwrap().unwrap();
            assert_eq!(group.directory(), Path::new("/sys/fs/cgroup/worker"));
            assert!(resolve(b"0::/../worker", mounts.as_bytes()).is_err());
        }
        assert!(resolve(b"0::/", covered.as_bytes()).is_err());
        let shadow = "1115 1114 0:27 / /sys/fs/cgroup rw - tmpfs tmpfs rw";
        assert!(resolve(b"0::/", format!("{visible}\n{shadow}").as_bytes()).is_err());
    }

    #[test]
    fn prefers_shallowest_bind_mount_over_later_narrower_mount() {
        let mounts = b"11 2 0:8 /user.slice /run/broad rw - cgroup2 none rw\n\
12 2 0:8 /user.slice/user-1000.slice /run/narrow rw - cgroup2 none rw\n";
        let cg = resolve(b"0::/user.slice/user-1000.slice/session\n", mounts)
            .unwrap()
            .unwrap();
        assert_eq!(
            cg.directory(),
            Path::new("/run/broad/user-1000.slice/session")
        );
    }
}
