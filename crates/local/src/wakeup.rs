//! Non-blocking OS `poll(2)` helpers for multiplexing terminal input with a local wakeup fd (#641).

use std::io;
use std::os::unix::io::RawFd;
use std::time::Duration;

/// Outcome of polling `STDIN_FILENO` alongside a non-blocking wakeup file descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PollWake {
    /// `STDIN_FILENO` is ready (or `EINTR` such as `SIGWINCH` interrupted `poll`).
    StdinReady { woke: bool },
    /// Only the wakeup fd became readable.
    WakeOnly,
    /// Timeout elapsed with neither fd ready.
    Timeout,
    /// `STDIN_FILENO` is not a pollable TTY (caller should use fallback polling).
    NotTty,
}

/// Poll `STDIN_FILENO` and `wakeup_fd` simultaneously using `libc::poll`.
pub fn poll_stdin_and_wakeup(wakeup_fd: RawFd, timeout: Duration) -> io::Result<PollWake> {
    if unsafe { libc::isatty(libc::STDIN_FILENO) } != 1 {
        return Ok(PollWake::NotTty);
    }
    let mut fds = [
        libc::pollfd {
            fd: libc::STDIN_FILENO,
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: wakeup_fd,
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    let timeout_ms = timeout.as_millis().min(i32::MAX as u128) as libc::c_int;
    let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
    if rc < 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            return Ok(PollWake::StdinReady { woke: false });
        }
        return Err(err);
    }
    if rc == 0 {
        return Ok(PollWake::Timeout);
    }
    if (fds[0].revents & libc::POLLNVAL) != 0 {
        return Ok(PollWake::NotTty);
    }
    let woke = (fds[1].revents & libc::POLLIN) != 0;
    let tty_ready = (fds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0;
    if tty_ready {
        Ok(PollWake::StdinReady { woke })
    } else if woke {
        Ok(PollWake::WakeOnly)
    } else {
        Ok(PollWake::Timeout)
    }
}

/// Poll a single wakeup file descriptor for readability until `timeout`.
pub fn poll_fd_readable(fd: RawFd, timeout: Duration) -> io::Result<bool> {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let timeout_ms = timeout.as_millis().min(i32::MAX as u128) as libc::c_int;
    let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
    if rc < 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            return Ok(false);
        }
        return Err(err);
    }
    Ok(rc > 0 && (pfd.revents & libc::POLLIN) != 0)
}
