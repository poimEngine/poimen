//! Run a short-lived tool with a deadline, without trusting it to exit or to
//! stop writing. The child leads its own process group so helpers go with it.
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const TICK: Duration = Duration::from_millis(50);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Finished {
    pub success: bool,
    /// The sink asked to stop, so the group was killed before it finished.
    pub stopped: bool,
}

/// Until `wait` succeeds the leader is unreaped, so its PID still names the group.
struct Group(Option<Child>);

impl Drop for Group {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            // SAFETY: the unreaped child keeps this process group ID reserved.
            unsafe { libc::killpg(child.id() as libc::pid_t, libc::SIGKILL) };
            let _ = child.wait();
        }
    }
}

/// Feed stdout to `sink` until it returns `false`, the tool ends, `until`
/// passes (`TimedOut`) or `cancelled` is true (`ConnectionAborted`).
pub fn run_piped(
    command: &mut Command,
    until: Instant,
    cancelled: &mut dyn FnMut() -> bool,
    sink: &mut dyn FnMut(&[u8]) -> bool,
) -> io::Result<Finished> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()?;
    let mut out = child.stdout.take().ok_or(io::ErrorKind::BrokenPipe)?;
    let mut group = Group(Some(child));
    let mut check = || {
        if cancelled() {
            Err(io::Error::from(io::ErrorKind::ConnectionAborted))
        } else if Instant::now() >= until {
            Err(io::Error::from(io::ErrorKind::TimedOut))
        } else {
            Ok(())
        }
    };
    let mut buffer = [0u8; 16 * 1024];
    loop {
        check()?;
        let mut fd = libc::pollfd {
            fd: out.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: fd is one initialized, writable pollfd for an open pipe.
        let ready = unsafe { libc::poll(&mut fd, 1, TICK.as_millis() as i32) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if ready == 0 {
            continue;
        }
        match out.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) if !sink(&buffer[..n]) => {
                return Ok(Finished {
                    success: false,
                    stopped: true,
                });
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    // A tool can close stdout and keep running.
    let mut pause = Duration::from_millis(1);
    loop {
        if let Some(status) = group.0.as_mut().and_then(|c| c.try_wait().transpose()) {
            let status = status?;
            group.0 = None;
            return Ok(Finished {
                success: status.success(),
                stopped: false,
            });
        }
        check()?;
        std::thread::sleep(pause);
        pause = (pause * 2).min(TICK);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str) -> Command {
        let mut c = Command::new("/bin/sh");
        c.args(["-c", script]);
        c
    }
    fn soon(ms: u64) -> Instant {
        Instant::now() + Duration::from_millis(ms)
    }

    #[test]
    fn output_and_exit_status_are_kept() {
        let mut seen = Vec::new();
        let done = run_piped(
            &mut sh("printf abc; exit 3"),
            soon(5000),
            &mut || false,
            &mut |b| {
                seen.extend_from_slice(b);
                true
            },
        )
        .unwrap();
        assert_eq!(seen, b"abc");
        assert!(!done.success && !done.stopped);
    }

    #[test]
    fn a_hung_tool_and_its_helper_die_at_the_deadline() {
        // The helper inherits stdout, so killing only the leader would block.
        let mut pid = Vec::new();
        let error = run_piped(
            &mut sh("sleep 60 & echo $!; wait"),
            soon(300),
            &mut || false,
            &mut |b| {
                pid.extend_from_slice(b);
                true
            },
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        let pid: i32 = String::from_utf8(pid).unwrap().trim().parse().unwrap();
        let end = soon(3000);
        while crate::process_birth(pid as u32).is_ok()
            && !std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .is_ok_and(|s| s.contains(") Z "))
        {
            assert!(Instant::now() < end, "helper {pid} survived");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn cancelling_and_stopping_do_not_wait_for_the_tool() {
        let start = Instant::now();
        let error = run_piped(
            &mut sh("exec sleep 60"),
            soon(30_000),
            &mut || true,
            &mut |_| true,
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::ConnectionAborted);
        let done = run_piped(&mut sh("yes"), soon(30_000), &mut || false, &mut |_| false).unwrap();
        assert!(done.stopped);
        let closed = run_piped(
            &mut sh("exec >&-; exec sleep 60"),
            soon(200),
            &mut || false,
            &mut |_| true,
        );
        assert_eq!(closed.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert!(start.elapsed() < Duration::from_secs(10));
    }
}
