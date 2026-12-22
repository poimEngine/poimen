use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;

/// Only positive evidence of disappearance can end a session without an exit report.
pub fn process_gone(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if pid <= 1 {
        return false;
    }
    // SAFETY: signal zero checks existence and sends no signal.
    if unsafe { libc::kill(pid, 0) } == -1 {
        return io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
    }
    #[cfg(target_os = "linux")]
    if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        return stat
            .rsplit_once(')')
            .is_some_and(|(_, tail)| matches!(tail.split_whitespace().next(), Some("Z" | "X")));
    }
    false
}

pub fn current_uid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

#[cfg(target_os = "linux")]
fn credentials(stream: &UnixStream) -> io::Result<(u32, libc::pid_t)> {
    let mut peer = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: the live fd is borrowed and both output buffers have the stated sizes.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut peer).cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    if len as usize != size_of::<libc::ucred>() {
        return Err(io::Error::other("missing peer credentials"));
    }
    Ok((peer.uid, peer.pid))
}

#[cfg(target_os = "macos")]
fn credentials(stream: &UnixStream) -> io::Result<(u32, libc::pid_t)> {
    let (mut uid, mut gid) = (0, 0);
    let mut pid: libc::pid_t = 0;
    let mut len = size_of::<libc::pid_t>() as libc::socklen_t;
    // SAFETY: all pointers are valid writable output buffers for the borrowed socket.
    unsafe {
        if libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) != 0
            || libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_LOCAL,
                libc::LOCAL_PEERPID,
                (&raw mut pid).cast(),
                &mut len,
            ) != 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    if len as usize != size_of::<libc::pid_t>() {
        return Err(io::Error::other("missing peer PID"));
    }
    Ok((uid, pid))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn credentials(_: &UnixStream) -> io::Result<(u32, libc::pid_t)> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "peer credentials unavailable",
    ))
}

/// Return the kernel session of an authenticated local peer. A PTY child
/// leads a new Unix session, inherited by the CLI it runs.
pub fn peer_session(stream: &UnixStream, owner: u32) -> io::Result<u32> {
    let (uid, pid) = credentials(stream)?;
    if uid != owner || pid <= 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unexpected Unix peer",
        ));
    }
    // SAFETY: pid is a positive kernel-provided process id. ESRCH fails closed.
    let sid = unsafe { libc::getsid(pid) };
    if sid <= 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(sid as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_the_owner_passes_the_unix_credential_check() {
        let (a, _b) = UnixStream::pair().unwrap();
        assert!(peer_session(&a, current_uid()).is_ok());
        assert_eq!(
            peer_session(&a, current_uid().wrapping_add(1))
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
    }
}
