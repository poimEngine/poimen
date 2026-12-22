//! Linux per-session process scope attribution, real memory telemetry, and safe cleanup (#62).
//!
//! Uses a delegated per-user cgroup v2 leaf when the host grants write access to the holder's
//! cgroup directory, and falls back honestly to `/proc` session/process-tree tracking with an
//! explicit `HolderCleanupCapability::ProcessGroupLimited` report when delegation is unavailable.

use crate::pty::{ExitInfo as PtyExitInfo, Pty};
use poimen_domain::session::SessionId;
use poimen_protocol::holder::HolderCleanupCapability;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

/// Strategy for creating a session process scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeMode {
    /// Use delegated cgroup v2 when available on this host, falling back honestly if unavailable.
    Auto,
    /// Explicitly disable delegated cgroup v2 (useful for deterministic fallback testing).
    ForceFallback { reason: String },
}

/// Real-time memory and process attribution snapshot for one session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeTelemetry {
    pub rss_bytes: Option<u64>,
    pub cgroup_memory_bytes: Option<u64>,
    pub scrollback_bytes: u64,
    pub descendant_count: u32,
    pub capability: HolderCleanupCapability,
}

impl ScopeTelemetry {
    pub fn effective_memory_bytes(&self) -> Option<u64> {
        self.cgroup_memory_bytes.or(self.rss_bytes)
    }
}

/// Structured outcome reported after explicitly terminating a session's process scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupOutcome {
    pub session: SessionId,
    pub capability: HolderCleanupCapability,
    pub reaped_pids: Vec<u32>,
    pub surviving_pids: Vec<u32>,
    pub reclaimed_bytes: Option<u64>,
    pub note: Option<String>,
}

/// Owned Linux process scope for one holder session.
#[derive(Debug)]
pub struct ProcessScope {
    session: SessionId,
    root_pid: u32,
    capability: HolderCleanupCapability,
    cgroup_dir: Option<PathBuf>,
}

impl ProcessScope {
    /// Attach a process scope to a freshly spawned session child `root_pid`.
    pub fn attach(session: SessionId, root_pid: u32, mode: ScopeMode) -> Self {
        match mode {
            ScopeMode::ForceFallback { reason } => Self {
                session,
                root_pid,
                capability: HolderCleanupCapability::ProcessGroupLimited { reason },
                cgroup_dir: None,
            },
            ScopeMode::Auto => {
                if env_disables_cgroup() {
                    return Self {
                        session,
                        root_pid,
                        capability: HolderCleanupCapability::ProcessGroupLimited {
                            reason: "delegated cgroup v2 disabled via POIMEN_DISABLE_CGROUP_SCOPE"
                                .to_string(),
                        },
                        cgroup_dir: None,
                    };
                }
                match try_create_delegated_cgroup(session, root_pid) {
                    Ok(dir) => Self {
                        session,
                        root_pid,
                        capability: HolderCleanupCapability::CgroupV2Delegated,
                        cgroup_dir: Some(dir),
                    },
                    Err(reason) => Self {
                        session,
                        root_pid,
                        capability: HolderCleanupCapability::ProcessGroupLimited { reason },
                        cgroup_dir: None,
                    },
                }
            }
        }
    }

    pub fn capability(&self) -> &HolderCleanupCapability {
        &self.capability
    }

    pub fn cgroup_dir(&self) -> Option<&Path> {
        self.cgroup_dir.as_deref()
    }

    /// Re-trigger `cgroup.kill` on a delegated cgroup v2 leaf during cleanup retry.
    /// Kernel-scoped to this session's cgroup so it cannot affect unrelated or reused PIDs.
    pub fn retry_kill_cgroup(&self) {
        if let Some(ref dir) = self.cgroup_dir {
            let _ = write_cgroup_kill(dir);
        }
    }

    /// Return all live, non-zombie PIDs currently attributable to this session (excluding the holder itself).
    pub fn attributable_pids(&self) -> Vec<u32> {
        let self_pid = std::process::id();
        let mut pids = BTreeSet::new();

        if let Some(ref dir) = self.cgroup_dir {
            for pid in read_cgroup_procs(dir) {
                if pid > 1 && pid != self_pid && is_live_non_zombie(pid) {
                    pids.insert(pid);
                }
            }
        }

        // Also union with /proc session + process-tree descendants of `root_pid` (covers fallback mode
        // and any child forked in the brief window before `root_pid` was moved into the leaf cgroup).
        for pid in proc_attributable_pids(self.root_pid, self_pid) {
            pids.insert(pid);
        }

        pids.into_iter().collect()
    }

    /// Collect live memory and process-count telemetry for this session.
    pub fn telemetry(&self, scrollback_bytes: u64) -> ScopeTelemetry {
        let pids = self.attributable_pids();
        let rss_bytes = if pids.is_empty() {
            None
        } else {
            pids.iter()
                .try_fold(0u64, |sum, &pid| sum.checked_add(read_proc_rss_bytes(pid)?))
        };
        let cgroup_memory_bytes = self
            .cgroup_dir
            .as_deref()
            .and_then(read_cgroup_memory_current);
        let descendant_count = pids.iter().filter(|&&p| p != self.root_pid).count() as u32;
        ScopeTelemetry {
            rss_bytes,
            cgroup_memory_bytes,
            scrollback_bytes,
            descendant_count,
            capability: self.capability.clone(),
        }
    }

    /// Terminate ONLY the processes attributable to this session and reap the direct PTY child.
    /// Never touches sibling sessions or unrelated processes.
    pub fn cleanup(
        &self,
        pty: &Mutex<Pty>,
        timeout: Duration,
    ) -> (CleanupOutcome, Option<PtyExitInfo>) {
        let before_mem = self.telemetry(0).effective_memory_bytes();
        let mut seen: BTreeSet<u32> = self.attributable_pids().into_iter().collect();
        let mut exit: Option<PtyExitInfo> = None;

        if let Some(ref dir) = self.cgroup_dir {
            let _ = write_cgroup_kill(dir);
        }
        let initial: Vec<u32> = seen.iter().copied().collect();
        kill_pids(&initial);
        let _ = pty.lock().unwrap_or_else(|e| e.into_inner()).kill();

        let deadline = Instant::now() + timeout;
        loop {
            if exit.is_none()
                && let Ok(Some(e)) = pty.lock().unwrap_or_else(|e| e.into_inner()).try_wait()
            {
                exit = Some(e);
            }
            let remaining = self.attributable_pids();
            for &pid in &remaining {
                seen.insert(pid);
            }
            if remaining.is_empty() && exit.is_some() {
                break;
            }
            if Instant::now() >= deadline {
                break;
            }
            if let Some(ref dir) = self.cgroup_dir {
                let _ = write_cgroup_kill(dir);
            }
            if !remaining.is_empty() {
                kill_pids(&remaining);
            }
            thread::sleep(Duration::from_millis(15));
        }

        let surviving_pids = self.attributable_pids();
        let surviving_set: BTreeSet<u32> = surviving_pids.iter().copied().collect();
        let reaped_pids: Vec<u32> = seen
            .into_iter()
            .filter(|pid| !surviving_set.contains(pid))
            .collect();
        let after_mem = self.telemetry(0).effective_memory_bytes();
        let reclaimed_bytes = before_mem
            .zip(after_mem)
            .map(|(before, after)| before.saturating_sub(after));

        if surviving_pids.is_empty() {
            self.remove_empty_cgroup();
        }

        let note = match &self.capability {
            HolderCleanupCapability::CgroupV2Delegated => None,
            HolderCleanupCapability::ProcessGroupLimited { reason } => Some(format!(
                "fallback session/tree cleanup ({reason}); descendants that call setsid() and reparent away may escape"
            )),
        };

        (
            CleanupOutcome {
                session: self.session,
                capability: self.capability.clone(),
                reaped_pids,
                surviving_pids,
                reclaimed_bytes,
                note,
            },
            exit,
        )
    }

    /// Reap a finite, non-interactive process group before returning its permit.
    /// The caller sets a new process group and holds the child at a readiness
    /// barrier while this scope is being attached.
    pub fn finish_validation(&self, child: &mut std::process::Child) -> std::io::Result<()> {
        if child.id() != self.root_pid || self.root_pid <= 1 {
            return Err(std::io::Error::other("unexpected validation leader"));
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(dir) = &self.cgroup_dir {
                let _ = write_cgroup_kill(dir);
            }
            let pids = self.attributable_pids();
            if pids.is_empty() && child.try_wait()?.is_some() {
                self.remove_empty_cgroup();
                return Ok(());
            }
            kill_pids(&pids);
            let _ = child.kill();
            if Instant::now() >= deadline {
                return Err(std::io::Error::other("validation cleanup incomplete"));
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Remove the empty leaf cgroup directory if one was created (safe on normal exit; kills nothing).
    pub fn remove_empty_cgroup(&self) {
        if let Some(ref dir) = self.cgroup_dir {
            let _ = fs::remove_dir(dir);
        }
    }
}

fn env_disables_cgroup() -> bool {
    matches!(
        std::env::var("POIMEN_DISABLE_CGROUP_SCOPE").as_deref(),
        Ok("1" | "true" | "TRUE" | "yes")
    )
}

fn current_cgroup_v2_dir() -> Result<PathBuf, String> {
    let dir = poimen_local::cgroup::CgroupV2::current()
        .map_err(|e| format!("cannot resolve cgroup v2 mount: {e}"))?
        .ok_or_else(|| "cgroup v2 unified hierarchy not mounted".to_string())?
        .directory()
        .to_path_buf();
    if !dir.is_dir() {
        return Err(format!("cgroup directory {} does not exist", dir.display()));
    }
    Ok(dir)
}

fn try_create_delegated_cgroup(session: SessionId, root_pid: u32) -> Result<PathBuf, String> {
    let parent = current_cgroup_v2_dir()?;
    let leaf_name = format!("poimen-{session}-{root_pid}-{}", std::process::id());
    let leaf = parent.join(leaf_name);

    if leaf.exists() {
        let _ = fs::remove_dir(&leaf);
    }
    fs::create_dir(&leaf).map_err(|e| {
        format!(
            "cannot create delegated cgroup leaf under {}: {e}",
            parent.display()
        )
    })?;

    let procs = leaf.join("cgroup.procs");
    if let Err(e) = fs::write(&procs, format!("{root_pid}\n")) {
        let _ = fs::remove_dir(&leaf);
        return Err(format!(
            "cannot migrate pid {root_pid} into {}: {e}",
            leaf.display()
        ));
    }

    Ok(leaf)
}

fn write_cgroup_kill(dir: &Path) -> std::io::Result<()> {
    fs::write(dir.join("cgroup.kill"), "1")
}

fn read_cgroup_procs(dir: &Path) -> Vec<u32> {
    let Ok(raw) = fs::read_to_string(dir.join("cgroup.procs")) else {
        return Vec::new();
    };
    raw.lines()
        .filter_map(|line| line.trim().parse::<u32>().ok())
        .collect()
}

fn read_cgroup_memory_current(dir: &Path) -> Option<u64> {
    fs::read_to_string(dir.join("memory.current"))
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
}

#[derive(Debug, Clone, Copy)]
struct ProcEntry {
    state: char,
    ppid: u32,
    pgrp: u32,
    sid: u32,
}

/// `comm` may hold any byte, so only the part after the last `)` must be text.
fn parse_proc_stat(stat: &[u8]) -> Option<ProcEntry> {
    let close = stat.iter().rposition(|b| *b == b')')?;
    let rest = std::str::from_utf8(&stat[close + 1..]).ok()?;
    let mut fields = rest.split_whitespace();
    let state = fields.next()?.chars().next()?;
    let ppid = fields.next()?.parse::<u32>().ok()?;
    let pgrp = fields.next()?.parse::<u32>().ok()?;
    let sid = fields.next()?.parse::<u32>().ok()?;
    Some(ProcEntry {
        state,
        ppid,
        pgrp,
        sid,
    })
}

fn is_live_non_zombie(pid: u32) -> bool {
    let Ok(stat) = fs::read(format!("/proc/{pid}/stat")) else {
        return false;
    };
    parse_proc_stat(&stat).is_some_and(|e| e.state != 'Z' && e.state != 'X')
}

/// Discover live non-zombie processes attributable to `root_pid` via `/proc`:
/// - `root_pid` itself (when live)
/// - processes whose session id (`sid`) or process group (`pgrp`) equals `root_pid`
/// - transitive `ppid` descendants of any attributable process
fn proc_attributable_pids(root_pid: u32, self_pid: u32) -> Vec<u32> {
    let Ok(dir) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut entries: BTreeMap<u32, ProcEntry> = BTreeMap::new();
    for entry in dir.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        if pid <= 1 || pid == self_pid {
            continue;
        }
        let Ok(stat) = fs::read(format!("/proc/{pid}/stat")) else {
            continue;
        };
        let Some(parsed) = parse_proc_stat(&stat) else {
            continue;
        };
        if parsed.state == 'Z' || parsed.state == 'X' {
            continue;
        }
        entries.insert(pid, parsed);
    }

    let mut owned = BTreeSet::new();
    for (&pid, info) in &entries {
        if pid == root_pid || info.sid == root_pid || info.pgrp == root_pid {
            owned.insert(pid);
        }
    }

    // Fixed-point expansion over parent -> child relationships.
    loop {
        let mut added = false;
        for (&pid, info) in &entries {
            if !owned.contains(&pid) && owned.contains(&info.ppid) {
                owned.insert(pid);
                added = true;
            }
        }
        if !added {
            break;
        }
    }

    owned.into_iter().collect()
}

/// An unavailable or malformed sample is different from a measured zero.
pub fn read_proc_rss_bytes(pid: u32) -> Option<u64> {
    let status = fs::read(format!("/proc/{pid}/status")).ok()?;
    parse_vm_rss_bytes(&String::from_utf8_lossy(&status))
}

fn parse_vm_rss_bytes(status: &str) -> Option<u64> {
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let mut fields = rest.split_whitespace();
            let kb = fields.next()?.parse::<u64>().ok()?;
            if fields.next() != Some("kB") {
                return None;
            }
            return kb.checked_mul(1024);
        }
    }
    None
}

fn kill_pids(pids: &[u32]) {
    for &pid in pids {
        let Ok(target) = libc::pid_t::try_from(pid) else {
            continue;
        };
        if target <= 1 || pid == std::process::id() {
            continue;
        }
        // SAFETY: target is one positive PID from the attributed process set.
        // Cleanup rechecks surviving members after delivery.
        unsafe {
            libc::kill(target, libc::SIGKILL);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rss_distinguishes_unavailable_from_zero() {
        assert_eq!(parse_vm_rss_bytes("VmRSS: 0 kB"), Some(0));
        assert_eq!(parse_vm_rss_bytes("VmRSS: 100 unknown"), None);
        assert_eq!(parse_vm_rss_bytes("Name: missing"), None);
        assert_eq!(read_proc_rss_bytes(u32::MAX), None);
    }

    #[test]
    fn direct_signal_targets_only_the_selected_child() {
        use std::os::unix::process::ExitStatusExt;
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("3")
            .spawn()
            .unwrap();
        kill_pids(&[child.id()]);
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGKILL));
    }

    #[test]
    fn parses_proc_stat_with_non_utf8_comm() {
        let stat = b"12345 (a\xff\xfe b) S 100 12345 12345 0 -1 4194304";
        let parsed = parse_proc_stat(stat).expect("valid stat line");
        assert_eq!((parsed.state, parsed.ppid, parsed.sid), ('S', 100, 12345));
        assert!(parse_proc_stat(b"12345 no parenthesis").is_none());
    }

    #[test]
    fn a_live_process_with_non_utf8_comm_is_found() {
        use std::io::Read;
        use std::process::{Command, Stdio};
        // Synchronize with the shell after it has set its own comm. Copying an
        // executable can race a parallel fork and fail at exec with ETXTBSY.
        let mut child = Command::new("/bin/sh")
            .args([
                "-c",
                r"printf 'pm\377sleep' > /proc/self/comm && printf x && read -r line",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdout.take().unwrap().read_exact(&mut [0]).unwrap();
        let comm = fs::read(format!("/proc/{}/comm", child.id())).unwrap();
        assert!(std::str::from_utf8(&comm).is_err(), "comm must be non-UTF8");
        assert!(is_live_non_zombie(child.id()));
        assert!(proc_attributable_pids(child.id(), std::process::id()).contains(&child.id()));
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn parses_proc_stat_with_spaces_and_parens_in_comm() {
        let stat = "12345 (my (weird) proc) S 100 12345 12345 0 -1 4194304";
        let parsed = parse_proc_stat(stat.as_bytes()).expect("valid stat line");
        assert_eq!(parsed.state, 'S');
        assert_eq!(parsed.ppid, 100);
        assert_eq!(parsed.pgrp, 12345);
        assert_eq!(parsed.sid, 12345);
    }

    #[test]
    fn parses_vm_rss_kb_into_bytes() {
        let status = "Name:\tsh\nVmPeak:\t   10000 kB\nVmRSS:\t    4096 kB\nThreads:\t1\n";
        assert_eq!(parse_vm_rss_bytes(status), Some(4096 * 1024));
    }
}
