//! What the kernel says about processes and memory: `/proc` on Linux, libproc, sysctl and Mach on macOS.
//! Failure to measure is never reported as zero.
use std::io;
use std::path::PathBuf;

/// One live process. Zombies are not listed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Process {
    pub pid: u32,
    pub parent: u32,
    pub group: u32,
    /// Kernel session. A PTY child leads one.
    pub session: u32,
    /// Short name of the program. Bytes that are not UTF-8 are replaced.
    pub name: String,
}

/// The live process `pid`, or `None` if it ended or cannot be read.
pub fn process(pid: u32) -> Option<Process> {
    look(pid).ok().flatten()
}

/// Like [`process`], but only `Ok(None)` proves that it ended.
pub(crate) fn look(pid: u32) -> io::Result<Option<Process>> {
    system::look(pid)
}

/// Every live process that the system lets this user see.
pub fn processes() -> Vec<Process> {
    system::pids().into_iter().filter_map(process).collect()
}

/// Resident memory. An unavailable or malformed sample is different from a measured zero.
pub fn resident_bytes(pid: u32) -> Option<u64> {
    system::resident_bytes(pid)
}

/// Total memory of the machine, and what new work can use without swapping, in bytes.
pub fn machine_memory() -> (Option<u64>, Option<u64>) {
    system::machine_memory()
}

/// Current directory of a process of this user.
pub fn working_dir(pid: u32) -> Option<PathBuf> {
    system::working_dir(pid)
}

#[cfg(not(target_os = "macos"))]
mod system {
    use super::Process;
    use std::{fs, io, path::PathBuf};

    pub fn pids() -> Vec<u32> {
        let Ok(dir) = fs::read_dir("/proc") else {
            return Vec::new();
        };
        dir.flatten()
            .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
            .collect()
    }

    pub fn look(pid: u32) -> io::Result<Option<Process>> {
        // A missing entry proves nothing: `/proc` can hide the processes of other users.
        parse_stat(pid, &fs::read(format!("/proc/{pid}/stat"))?)
            .ok_or_else(|| io::ErrorKind::InvalidData.into())
    }

    /// `pid (comm) S ppid pgrp session ...`. `comm` may hold any byte, `)` included, so only the
    /// part after the last `)` must be text. `Some(None)` is a zombie.
    fn parse_stat(pid: u32, stat: &[u8]) -> Option<Option<Process>> {
        let open = stat.iter().position(|b| *b == b'(')?;
        let close = stat.iter().rposition(|b| *b == b')')?;
        let mut fields = std::str::from_utf8(&stat[close + 1..])
            .ok()?
            .split_ascii_whitespace();
        if matches!(fields.next()?, "Z" | "X") {
            return Some(None);
        }
        let mut id = || fields.next()?.parse().ok();
        Some(Some(Process {
            pid,
            parent: id()?,
            group: id()?,
            session: id()?,
            name: String::from_utf8_lossy(stat.get(open + 1..close)?).into_owned(),
        }))
    }

    fn kib(text: &str, name: &str) -> Option<u64> {
        let mut fields = text
            .lines()
            .find_map(|line| line.strip_prefix(name))?
            .split_whitespace();
        let value = fields.next()?.parse::<u64>().ok()?;
        (fields.next() == Some("kB")).then_some(())?;
        value.checked_mul(1024)
    }

    pub fn resident_bytes(pid: u32) -> Option<u64> {
        let status = fs::read(format!("/proc/{pid}/status")).ok()?;
        kib(&String::from_utf8_lossy(&status), "VmRSS:")
    }

    pub fn machine_memory() -> (Option<u64>, Option<u64>) {
        let text = fs::read_to_string("/proc/meminfo").unwrap_or_default();
        (kib(&text, "MemTotal:"), kib(&text, "MemAvailable:"))
    }

    pub fn working_dir(pid: u32) -> Option<PathBuf> {
        fs::read_link(format!("/proc/{pid}/cwd")).ok()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn stat_is_read_with_any_name_and_without_zombies() {
            let read = |stat: &[u8]| parse_stat(12345, stat);
            let odd = read(b"12345 (a\xff\xfe b) S 100 12 13 0 -1 4194304")
                .unwrap()
                .unwrap();
            assert_eq!((odd.parent, odd.group, odd.session), (100, 12, 13));
            let weird = read(b"12345 (my (weird) proc) S 100 12345 12345 0 -1")
                .unwrap()
                .unwrap();
            assert_eq!(
                (weird.name.as_str(), weird.parent),
                ("my (weird) proc", 100)
            );
            assert!(read(b"12345 no parenthesis").is_none());
            assert!(read(b"12345 )( S 1 1 1").is_none());
            assert_eq!(read(b"12345 (sh) Z 100 12345 12345 0"), Some(None));
        }

        #[test]
        fn memory_needs_a_known_unit() {
            let status = "Name:\tsh\nVmPeak:\t   10000 kB\nVmRSS:\t    4096 kB\nThreads:\t1\n";
            assert_eq!(kib(status, "VmRSS:"), Some(4096 * 1024));
            assert_eq!(kib("VmRSS: 0 kB", "VmRSS:"), Some(0));
            assert_eq!(kib("VmRSS: 100 unknown", "VmRSS:"), None);
            assert_eq!(kib("Name: missing", "VmRSS:"), None);
        }
    }
}

#[cfg(target_os = "macos")]
pub(crate) use system::birth;

#[cfg(target_os = "macos")]
mod system {
    use super::Process;
    use std::ffi::{OsStr, c_char};
    use std::os::unix::ffi::OsStrExt;
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};
    use std::{io, mem, path::PathBuf, ptr};

    fn text(bytes: &[c_char]) -> Vec<u8> {
        bytes
            .iter()
            .map(|b| *b as u8)
            .take_while(|b| *b != 0)
            .collect()
    }

    /// # Safety
    /// `T` must be the plain C record that `flavor` returns.
    unsafe fn info<T>(pid: u32, flavor: libc::c_int) -> io::Result<T> {
        let pid = libc::c_int::try_from(pid).map_err(|_| io::ErrorKind::InvalidInput)?;
        let mut record = mem::MaybeUninit::<T>::uninit();
        let size = size_of::<T>() as libc::c_int;
        // SAFETY: the buffer is writable and has the stated size.
        let read = unsafe { libc::proc_pidinfo(pid, flavor, 0, record.as_mut_ptr().cast(), size) };
        if read != size {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the complete record was returned.
        Ok(unsafe { record.assume_init() })
    }

    pub fn pids() -> Vec<u32> {
        // SAFETY: without a buffer the call only returns how many entries to expect.
        let count = unsafe { libc::proc_listallpids(ptr::null_mut(), 0) };
        // Room for processes that start between both calls.
        let mut pids = vec![0i32; usize::try_from(count).unwrap_or(0) + 64];
        let size = size_of_val(pids.as_slice()) as libc::c_int;
        // SAFETY: the buffer is writable and has the stated size.
        let count = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), size) };
        pids.truncate(usize::try_from(count).unwrap_or(0));
        pids.into_iter()
            .filter_map(|pid| u32::try_from(pid).ok())
            .collect()
    }

    /// The short record is the one that the kernel also gives for processes of other users, such as
    /// the `login` of root above a shell in Terminal.
    pub fn look(pid: u32) -> io::Result<Option<Process>> {
        // SAFETY: this flavor returns this record.
        let info: libc::proc_bsdshortinfo = match unsafe { info(pid, libc::PROC_PIDT_SHORTBSDINFO) }
        {
            Ok(info) => info,
            // Zombies included.
            Err(e) if e.raw_os_error() == Some(libc::ESRCH) => return Ok(None),
            Err(e) => return Err(e),
        };
        if info.pbsi_status == libc::SZOMB {
            return Ok(None);
        }
        // SAFETY: getsid only reads. pid was accepted as a positive process id above.
        let session = unsafe { libc::getsid(pid as libc::pid_t) };
        let session = u32::try_from(session).map_err(|_| io::Error::last_os_error())?;
        Ok(Some(Process {
            pid,
            parent: info.pbsi_ppid,
            group: info.pbsi_pgid,
            session,
            name: String::from_utf8_lossy(&text(&info.pbsi_comm)).into_owned(),
        }))
    }

    pub fn resident_bytes(pid: u32) -> Option<u64> {
        // SAFETY: this flavor returns this record.
        match unsafe { info::<libc::proc_taskinfo>(pid, libc::PROC_PIDTASKINFO) } {
            Ok(info) => Some(info.pti_resident_size),
            Err(e) if e.raw_os_error() == Some(libc::EPERM) => foreign_resident_bytes(pid),
            Err(_) => None,
        }
    }

    /// A terminal that runs `sudo` or `top` holds a process of root, and the kernel tells its memory
    /// only to root. The `ps` of the system is setuid for this purpose. Starting it takes longer than
    /// admission waits for a sample, so the answer serves the next attempts for a moment.
    fn foreign_resident_bytes(pid: u32) -> Option<u64> {
        const MAX_AGE: Duration = Duration::from_secs(2);
        type Sample = (u32, String, Instant, u64);
        static SAMPLES: Mutex<Vec<Sample>> = Mutex::new(Vec::new());
        let birth = birth(pid).ok()?;
        let mut samples = SAMPLES.lock().unwrap_or_else(|e| e.into_inner());
        samples.retain(|(_, _, at, _)| at.elapsed() < MAX_AGE);
        if let Some(s) = samples.iter().find(|s| s.0 == pid && s.1 == birth) {
            return Some(s.3);
        }
        let out = std::process::Command::new("/bin/ps")
            .args(["-o", "rss=", "-p", &pid.to_string()])
            .stdin(std::process::Stdio::null())
            .output()
            .ok()?;
        let kib: u64 = std::str::from_utf8(&out.stdout).ok()?.trim().parse().ok()?;
        let bytes = kib.checked_mul(1024)?;
        samples.push((pid, birth, Instant::now(), bytes));
        Some(bytes)
    }

    /// Start time. `KERN_PROC` answers for the processes of any user, so that a program that becomes
    /// root keeps its identity.
    pub fn birth(pid: u32) -> io::Result<String> {
        // `kinfo_proc` has 648 bytes on 64 bits. It begins with the start time (`timeval`), and the
        // PID is at byte 40. libc does not define it.
        const SIZE: usize = 648;
        let mut record = [0u64; SIZE / 8];
        let mut len = SIZE;
        let id = libc::c_int::try_from(pid).map_err(|_| io::ErrorKind::InvalidInput)?;
        let mut name = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PID, id];
        // SAFETY: name and record are live and have the stated sizes. Nothing is written to the kernel.
        let failed = unsafe {
            libc::sysctl(
                name.as_mut_ptr(),
                name.len() as libc::c_uint,
                record.as_mut_ptr().cast(),
                &mut len,
                ptr::null_mut(),
                0,
            )
        } != 0;
        if failed {
            return Err(io::Error::last_os_error());
        }
        if len == 0 {
            return Err(io::Error::from_raw_os_error(libc::ESRCH));
        }
        if len != SIZE || record[5] as u32 != pid {
            return Err(io::Error::other("unexpected process record"));
        }
        Ok(format!("{}:{}", record[0], record[1] as u32))
    }

    pub fn machine_memory() -> (Option<u64>, Option<u64>) {
        let mut total = 0u64;
        let mut len = size_of::<u64>();
        // SAFETY: the output buffer is writable and has the stated size.
        let ok = unsafe {
            libc::sysctlbyname(
                c"hw.memsize".as_ptr(),
                (&raw mut total).cast(),
                &mut len,
                ptr::null_mut(),
                0,
            )
        } == 0;
        (
            (ok && len == size_of::<u64>() && total > 0).then_some(total),
            available(),
        )
    }

    /// Free pages, file pages and purgeable pages: what Activity Monitor calls free and cached.
    /// Memory that the kernel could still compress is not counted.
    fn available() -> Option<u64> {
        // Every call to mach_host_self takes another reference, so ask once.
        static HOST: OnceLock<libc::mach_port_t> = OnceLock::new();
        #[allow(deprecated)] // The replacement is another dependency.
        // SAFETY: no preconditions.
        let host = *HOST.get_or_init(|| unsafe { libc::mach_host_self() });
        // SAFETY: the record is plain integers, for which zero is valid.
        let mut vm: libc::vm_statistics64 = unsafe { mem::zeroed() };
        let mut count = libc::HOST_VM_INFO64_COUNT;
        // SAFETY: the buffer is writable and count states its size in integers.
        let status = unsafe {
            libc::host_statistics64(host, libc::HOST_VM_INFO64, (&raw mut vm).cast(), &mut count)
        };
        // SAFETY: sysconf has no preconditions.
        let page = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).ok()?;
        if status != libc::KERN_SUCCESS {
            return None;
        }
        // Speculative pages are both free and file pages.
        let pages = u64::from(vm.free_count)
            .saturating_sub(u64::from(vm.speculative_count))
            .checked_add(u64::from(vm.external_page_count))?
            .checked_add(u64::from(vm.purgeable_count))?;
        pages.checked_mul(page)
    }

    pub fn working_dir(pid: u32) -> Option<PathBuf> {
        // SAFETY: this flavor returns this record.
        let info: libc::proc_vnodepathinfo =
            unsafe { info(pid, libc::PROC_PIDVNODEPATHINFO) }.ok()?;
        let path = text(info.pvi_cdir.vip_path.as_flattened());
        (!path.is_empty()).then(|| PathBuf::from(OsStr::from_bytes(&path)))
    }
}

/// Unprivileged allocatable bytes on the filesystem used for a task.
pub fn filesystem_available(path: &std::path::Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut out = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: the path is NUL-terminated and statvfs initializes out on success.
    let stat = unsafe {
        if libc::statvfs(path.as_ptr(), out.as_mut_ptr()) != 0 {
            return None;
        }
        out.assume_init()
    };
    u64::try_from(u128::from(stat.f_bavail) * u128::from(stat.f_frsize)).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn a_live_child_is_found_measured_and_gone_after_it_ends() {
        let dir = std::env::temp_dir().canonicalize().unwrap();
        let mut child = Command::new("/bin/sleep")
            .arg("30")
            .current_dir(&dir)
            .spawn()
            .unwrap();
        let pid = child.id();
        let seen = processes().into_iter().find(|p| p.pid == pid).unwrap();
        assert_eq!(seen.parent, std::process::id());
        assert_eq!(seen.name, "sleep");
        // SAFETY: both calls only read.
        let (group, session) = unsafe { (libc::getpgid(0), libc::getsid(0)) };
        assert_eq!((seen.group, seen.session), (group as u32, session as u32));
        assert!(resident_bytes(pid).unwrap() > 0);
        assert_eq!(working_dir(pid), Some(dir));
        let birth = crate::process_birth(pid).unwrap();
        assert_eq!(crate::process_birth(pid).unwrap(), birth);
        assert!(!crate::process_gone(pid));

        // Not reaped yet: a zombie is over, although its PID is still taken.
        child.kill().unwrap();
        let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !crate::process_gone(pid) {
            assert!(std::time::Instant::now() < end, "still alive");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(process(pid), None);
        child.wait().unwrap();
        assert_eq!(resident_bytes(pid), None);
        assert!(crate::process_birth(pid).is_err());
    }

    #[test]
    fn a_process_of_another_user_is_known_and_measured() {
        // The first process belongs to root on both systems.
        let first = process(1).unwrap();
        assert_eq!(first.pid, 1);
        assert!(crate::process_birth(1).is_ok());
        assert!(resident_bytes(1).unwrap() > 0);
        assert_eq!(resident_bytes(u32::MAX), None);
        assert_eq!(process(u32::MAX), None);
    }

    #[test]
    fn the_machine_has_memory_and_part_of_it_is_available() {
        let (total, available) = machine_memory();
        let (total, available) = (total.unwrap(), available.unwrap());
        assert!(
            available > 0 && available <= total,
            "{available} of {total}"
        );
        assert!(total >= 1 << 28, "{total}");
    }
}
