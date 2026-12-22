//! A holder runs in its own process. Each managed holder locks the byte at its
//! PID in one private file shared by this runtime. The kernel drops the lock on
//! exit, even after a crash. Never reopen this file in the same holder process.
//! The probes can only restrict a client, never grant it an identity.
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;

pub(super) struct Identity {
    holders: Option<File>,
}

impl Identity {
    pub(super) fn publish(session_dir: &Path) -> io::Result<Self> {
        let sessions = session_dir.parent().filter(|dir| dir.ends_with("sessions"));
        let holders = if let Some(dir) = sessions {
            let file = poimen_local::private_lock_file(&dir.join(".holders.lock"))?;
            record(&file, libc::F_SETLK, std::process::id())?;
            Some(file)
        } else {
            // Standalone library users can run a single holder without a runtime.
            None
        };
        Ok(Self { holders })
    }

    pub(super) fn confined(&self, lineage: &[u32], child: u32) -> io::Result<bool> {
        if lineage.contains(&child) {
            return Ok(true);
        }
        // Skip SID and the peer itself. F_GETLK reports only other processes'
        // locks, so check our own PID explicitly.
        for &pid in lineage.iter().skip(2) {
            if pid == std::process::id() {
                return Ok(true);
            }
            if let Some(file) = &self.holders {
                let lock = record(file, libc::F_GETLK, pid)?;
                if lock.l_type != libc::F_UNLCK as libc::c_short {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

fn record(file: &File, op: libc::c_int, pid: u32) -> io::Result<libc::flock> {
    // SAFETY: flock consists of integer fields. Zero any platform-specific fields.
    let mut lock: libc::flock = unsafe { std::mem::zeroed() };
    lock.l_type = libc::F_WRLCK as _;
    lock.l_whence = libc::SEEK_SET as _;
    lock.l_start = pid.into();
    lock.l_len = 1;
    // SAFETY: the borrowed descriptor and writable record outlive this nonblocking call.
    if unsafe { libc::fcntl(file.as_raw_fd(), op, &raw mut lock) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(lock)
}
