//! Finite validation permits shared by independent launchers. A short
//! directory lock serializes changes. Each supervisor holds its own ticket
//! lock through cleanup. A closed file descriptor cannot leave a live claim.
use crate::{admission::host, queue};
use poimen_local::{current_uid, private_lock_file};
use poimen_sdk::{
    ResourceGovernor, ValidationHeadroom, ValidationInput, ValidationJob, ValidationLimits,
    ValidationMode, ValidationPlan, ValidationQueueReason, ValidationStop, plan_validation,
};
use sha2::{Digest, Sha256};
use std::fs::{self, File, TryLockError};
use std::io;
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug)]
pub enum Failure {
    UnsafeRuntime,
    QueueFull,
    InvalidInput,
    Stopped(ValidationStop),
}

impl From<io::Error> for Failure {
    fn from(_: io::Error) -> Self {
        Self::UnsafeRuntime
    }
}

/// Track the identity of each selected file, including atomic replacements
/// with identical contents. Reject links and special files before opening.
pub fn fingerprint(paths: &[PathBuf]) -> Result<ValidationInput, Failure> {
    if paths.is_empty() {
        return Err(Failure::InvalidInput);
    }
    let mut hash = Sha256::new();
    for path in paths {
        let m = fs::symlink_metadata(path).map_err(|_| Failure::InvalidInput)?;
        if !m.is_file() {
            return Err(Failure::InvalidInput);
        }
        for field in [
            m.dev(),
            m.ino(),
            m.len(),
            m.mtime() as u64,
            m.mtime_nsec() as u64,
            m.ctime() as u64,
            m.ctime_nsec() as u64,
        ] {
            hash.update(field.to_le_bytes());
        }
    }
    Ok(ValidationInput(hash.finalize().into()))
}

fn private_dir(path: &Path) -> io::Result<()> {
    let m = path.symlink_metadata()?;
    if !path.is_absolute()
        || !m.is_dir()
        || m.uid() != current_uid()
        || m.mode() & 0o777 != 0o700
        || path.canonicalize()? != path
    {
        return Err(io::Error::other("unsafe validation runtime"));
    }
    Ok(())
}

fn root() -> io::Result<PathBuf> {
    let base = match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(base) => PathBuf::from(base),
        None => {
            let dir = crate::transport::default_runtime_dir()?;
            poimen_local::ensure_owned_dir(&dir, current_uid())?;
            dir
        }
    };
    private_dir(&base)?;
    let dir = base.join("poimen-validation-v1");
    if let Err(e) = fs::DirBuilder::new().mode(0o700).create(&dir)
        && e.kind() != io::ErrorKind::AlreadyExists
    {
        return Err(e);
    }
    private_dir(&dir)?;
    Ok(dir)
}

fn try_lock(file: &File) -> io::Result<bool> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

struct Ticket {
    path: PathBuf,
    file: File,
    number: u64,
}

impl Drop for Ticket {
    fn drop(&mut self) {
        // If another supervisor is scanning, let the next sweep remove
        // this ticket after the kernel releases our descriptor.
        if let Some(dir) = self.path.parent()
            && let Ok(gate) = private_lock_file(&dir.join("gate"))
            && try_lock(&gate).unwrap_or(false)
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Keep this handle alive until the process scope is empty.
pub struct Permit {
    _ticket: Ticket,
    pub plan: ValidationPlan,
    pub queued_for: Duration,
    pub last_wait: Option<ValidationQueueReason>,
}

#[derive(Default)]
struct Line {
    active: Vec<(ValidationLimits, bool)>,
    first: Option<u64>,
    last: u64,
    count: usize,
}

impl Line {
    // All reads and writes happen under gate. An empty locked ticket is
    // pending. Five bytes encode workers, concurrency and exclusivity.
    fn inspect(dir: &Path) -> Result<Self, Failure> {
        let mut line = Self::default();
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            if path.file_name().is_some_and(|n| n == "gate") {
                continue;
            }
            let n = path
                .file_name()
                .and_then(|s| s.to_str())
                .and_then(|s| s.strip_suffix(".job"))
                .and_then(|s| s.parse::<u64>().ok())
                .ok_or(Failure::UnsafeRuntime)?;
            if n == 0 || path != dir.join(format!("{n}.job")) {
                return Err(Failure::UnsafeRuntime);
            }
            let file = private_lock_file(&path)?;
            if try_lock(&file)? {
                fs::remove_file(&path)?;
                continue;
            }
            line.last = line.last.max(n);
            line.count += 1;
            match file.metadata()?.len() {
                0 => line.first = Some(line.first.unwrap_or(n).min(n)),
                5 => {
                    let mut data = [0; 5];
                    file.read_exact_at(&mut data, 0)?;
                    let [a, b, c, d, exclusive] = data;
                    if exclusive > 1 {
                        return Err(Failure::UnsafeRuntime);
                    }
                    let limits = ValidationLimits::new(
                        u16::from_be_bytes([a, b]),
                        u16::from_be_bytes([c, d]),
                    )
                    .ok_or(Failure::UnsafeRuntime)?;
                    line.active.push((limits, exclusive != 0));
                }
                _ => return Err(Failure::UnsafeRuntime),
            }
        }
        Ok(line)
    }
}

fn memory() -> ValidationHeadroom {
    validation_headroom(host::measure())
}

fn validation_headroom(snapshot: Option<poimen_sdk::HostMemorySnapshot>) -> ValidationHeadroom {
    let Some(m) = snapshot else {
        return ValidationHeadroom::default();
    };
    // measure already folds in the minimum over cgroup ancestors.
    ValidationHeadroom {
        host_bytes: Some(m.available_bytes),
        ancestor_bytes: Some(m.available_bytes),
        // This is a per-validation ceiling. System usage has already
        // reduced available_bytes and does not belong to Poimen's budget.
        budget_bytes: Some(m.budget_bytes),
    }
}

pub fn acquire(
    job: &ValidationJob,
    governor: &dyn ResourceGovernor,
    cancelled: impl Fn() -> bool,
) -> Result<Permit, Failure> {
    let dir = root()?;
    let start = Instant::now();
    let mut ticket = None;
    let mut last_wait = None;
    loop {
        if cancelled() {
            job.cancel();
        }
        job.check(Instant::now(), job.input())
            .map_err(Failure::Stopped)?;
        let headroom = match job.mode() {
            ValidationMode::Adaptive => memory(),
            _ => ValidationHeadroom::default(),
        };
        let plan = plan_validation(governor, job.mode(), headroom);
        let gate = private_lock_file(&dir.join("gate"))?;
        if try_lock(&gate)? {
            let line = Line::inspect(&dir)?;
            if ticket.is_none() {
                if line.count >= queue::CAPACITY {
                    return Err(Failure::QueueFull);
                }
                let number = line.last.checked_add(1).ok_or(Failure::QueueFull)?;
                let path = dir.join(format!("{number}.job"));
                let file = private_lock_file(&path)?;
                if !try_lock(&file)? || file.metadata()?.len() != 0 {
                    return Err(Failure::UnsafeRuntime);
                }
                ticket = Some(Ticket { path, file, number });
            }
            let own = ticket.as_ref().unwrap();
            let reason = if line.first.is_some_and(|n| n != own.number) {
                Some(ValidationQueueReason::AtCapacity)
            } else {
                job.queue_reason(&plan, &line.active)
            };
            if let Some(reason) = reason {
                last_wait = Some(reason);
            } else {
                let [a, b] = plan.limits.workers.get().to_be_bytes();
                let [c, d] = plan.limits.max_concurrent.get().to_be_bytes();
                own.file
                    .write_all_at(&[a, b, c, d, u8::from(job.exclusive())], 0)?;
                return Ok(Permit {
                    _ticket: ticket.take().unwrap(),
                    plan,
                    queued_for: start.elapsed(),
                    last_wait,
                });
            }
        }
        drop(gate);
        let delay = Duration::from_millis(15) + queue::jitter(10);
        thread::sleep(delay.min(job.deadline().saturating_duration_since(Instant::now())));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unrelated_host_usage_is_not_a_validation_commitment() {
        let usable = |available: u64, budget: u64| {
            validation_headroom(Some(poimen_sdk::HostMemorySnapshot {
                total_bytes: 16 << 30,
                available_bytes: available << 20,
                budget_bytes: budget << 20,
            }))
            .usable_bytes()
        };
        assert_eq!(usable(4096, 2048), Some(2048 << 20));
        assert_eq!(usable(256, 2048), Some(256 << 20));
        assert_eq!(usable(4096, 0), Some(0));
        assert_eq!(validation_headroom(None).usable_bytes(), None);
    }
}
