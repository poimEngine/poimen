use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::time::Duration;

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
    // A zombie still answers signals.
    matches!(crate::process::look(pid as u32), Ok(None))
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

/// Detect a disconnected requester without consuming a pipelined frame or
/// treating a write-half close as cancellation.
pub fn disconnected(stream: &impl AsRawFd) -> io::Result<bool> {
    let socket = stream.as_raw_fd();
    // Linux always reports a hang-up. macOS reports only what is asked: on a socket, the read side
    // also ends with a half-close, so ask about the write side. A pipe only has the read side.
    let (mut events, mut ended) = (0, libc::POLLHUP | libc::POLLERR | libc::POLLNVAL);
    if cfg!(target_os = "macos") {
        let (mut kind, mut len) = (0i32, size_of::<i32>() as libc::socklen_t);
        // SAFETY: the descriptor is borrowed and the output buffer has the stated size.
        let is_socket = unsafe {
            libc::getsockopt(
                socket,
                libc::SOL_SOCKET,
                libc::SO_TYPE,
                (&raw mut kind).cast(),
                &mut len,
            )
        } == 0;
        if is_socket {
            events = libc::POLLOUT;
        } else {
            events = libc::POLLHUP;
            // Devices such as /dev/null cannot be polled there.
            ended = libc::POLLHUP;
        }
    }
    let mut fd = libc::pollfd {
        fd: socket,
        events,
        revents: 0,
    };
    // SAFETY: fd is a valid, writable single-element array for the duration of poll.
    if unsafe { libc::poll(&mut fd, 1, 0) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fd.revents & ended != 0)
}

/// Wait at most `limit` for a client. Unlike a sleep, it answers at once, and macOS can make the short
/// sleeps of an idle process much longer.
pub fn wait_client(listener: &UnixListener, limit: Duration) {
    let mut fd = libc::pollfd {
        fd: listener.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: fd is a valid, writable single-element array for the duration of poll. The caller
    // accepts next, so an early return or an error costs nothing.
    unsafe { libc::poll(&mut fd, 1, limit.as_millis() as libc::c_int) };
}

/// Check the process on this connection, independently of on-disk metadata.
pub fn peer_pid(stream: &UnixStream, owner: u32) -> io::Result<u32> {
    let (uid, pid) = credentials(stream)?;
    if uid != owner || pid <= 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unexpected Unix peer",
        ));
    }
    Ok(pid as u32)
}

/// A PID alone can name a different process after exit or reboot.
#[cfg(target_os = "linux")]
pub fn process_birth(pid: u32) -> io::Result<String> {
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
    let stat = std::fs::read(format!("/proc/{pid}/stat"))?;
    // comm may contain spaces, closing parentheses and non-UTF8 bytes.
    let ticks = stat
        .rsplitn(2, |b| *b == b')')
        .next()
        .and_then(|tail| std::str::from_utf8(tail).ok())
        .and_then(|s| s.split_ascii_whitespace().nth(19)) // field 22, starting at field 3
        .and_then(|s| s.parse::<u64>().ok())
        .ok_or_else(|| io::Error::other("missing process start time"))?;
    Ok(format!("{}:{ticks}", boot.trim()))
}

#[cfg(target_os = "macos")]
pub fn process_birth(pid: u32) -> io::Result<String> {
    crate::process::birth(pid)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn process_birth(_: u32) -> io::Result<String> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "process identity unavailable",
    ))
}

/// Return the kernel session of an authenticated local peer. A PTY child
/// leads a new Unix session, inherited by the CLI it runs.
pub fn peer_session(stream: &UnixStream, owner: u32) -> io::Result<u32> {
    let pid = peer_pid(stream, owner)? as libc::pid_t;
    // SAFETY: pid is a positive kernel-provided process id. ESRCH fails closed.
    let sid = unsafe { libc::getsid(pid) };
    if sid <= 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(sid as u32)
}

/// Identities that may place the peer inside a managed PTY, closest first: its own kernel
/// session, then its own PID and the PID of each ancestor. A process that runs `setsid` leaves
/// the PTY session but still descends from the PTY's shell, so the ancestors keep it attributable.
/// An incomplete walk cannot establish that the caller is an external operator.
pub fn peer_lineage(stream: &UnixStream, owner: u32) -> io::Result<Vec<u32>> {
    let sid = peer_session(stream, owner)?;
    let pid = peer_pid(stream, owner)?;
    walk_lineage(sid, pid, parent_pid)
}

fn walk_lineage(
    sid: u32,
    mut pid: u32,
    parent: impl Fn(u32) -> io::Result<u32>,
) -> io::Result<Vec<u32>> {
    let mut lineage = vec![sid];
    while pid > 1 {
        if lineage.len() > 64 {
            return Err(io::Error::other("incomplete peer ancestry"));
        }
        lineage.push(pid);
        pid = parent(pid)?;
    }
    Ok(lineage)
}

#[cfg(target_os = "linux")]
fn parent_pid(pid: u32) -> io::Result<u32> {
    let stat = std::fs::read(format!("/proc/{pid}/stat"))?;
    stat.iter()
        .rposition(|b| *b == b')')
        .and_then(|close| std::str::from_utf8(&stat[close + 1..]).ok())
        .and_then(|tail| tail.split_ascii_whitespace().nth(1)?.parse().ok())
        .ok_or_else(|| io::Error::other("missing parent PID"))
}

#[cfg(not(target_os = "linux"))]
fn parent_pid(pid: u32) -> io::Result<u32> {
    crate::process::look(pid)?
        .map(|p| p.parent)
        .ok_or_else(|| io::Error::other("missing parent PID"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn incomplete_ancestry_is_not_an_external_peer() {
        assert!(walk_lineage(7, 42, |pid| Ok(pid + 1)).is_err());
        assert!(walk_lineage(7, 42, |_| Err(io::ErrorKind::NotFound.into())).is_err());
        assert_eq!(walk_lineage(7, 42, |_| Ok(1)).unwrap(), [7, 42]);
    }

    #[test]
    fn only_a_closed_peer_is_disconnected() {
        use std::io::Write;
        let (ours, mut peer) = UnixStream::pair().unwrap();
        assert!(!disconnected(&ours).unwrap());
        peer.write_all(b"pipelined").unwrap();
        assert!(!disconnected(&ours).unwrap());
        peer.shutdown(std::net::Shutdown::Write).unwrap();
        assert!(!disconnected(&ours).unwrap(), "a half-close is not an end");
        // A child that another test is starting can hold a copy until its exec.
        let ends = |fd: &dyn AsRawFd| {
            (0..500).any(|_| {
                std::thread::sleep(Duration::from_millis(10));
                disconnected(&fd.as_raw_fd()).unwrap()
            })
        };
        drop(peer);
        assert!(ends(&ours));

        let (reader, writer) = io::pipe().unwrap();
        assert!(!disconnected(&reader).unwrap());
        drop(writer);
        assert!(ends(&reader));
        assert!(!disconnected(&std::fs::File::open("/dev/null").unwrap()).unwrap());
    }

    #[test]
    fn lineage_starts_with_the_session_and_follows_the_parents() {
        let (a, _b) = UnixStream::pair().unwrap();
        let lineage = peer_lineage(&a, current_uid()).unwrap();
        assert_eq!(lineage[0], peer_session(&a, current_uid()).unwrap());
        assert_eq!(lineage[1], std::process::id());
        let parent = std::os::unix::process::parent_id();
        if parent > 1 {
            assert_eq!(lineage[2], parent);
        }
    }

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
