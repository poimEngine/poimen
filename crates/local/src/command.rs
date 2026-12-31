//! Run a short-lived tool with a deadline, without trusting it to exit or to
//! stop writing. The child leads its own process group so helpers go with it.
//! A group is asked to stop before it is killed: Git removes its lock files
//! on SIGTERM, and a stale `index.lock` would block the repository.
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const TICK: Duration = Duration::from_millis(50);
const GRACE: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Finished {
    pub success: bool,
    /// The sink asked to stop, so the group was killed before it finished.
    pub stopped: bool,
    /// `None` when the group was stopped or a signal ended the tool.
    pub code: Option<i32>,
}

/// Until `wait` succeeds the leader is unreaped, so its PID still names the group.
pub struct Group(Option<Child>);

impl Group {
    /// The caller owns the two pipe ends. Dropping the guard also reaps any surviving group helpers.
    pub fn open_stdio(
        command: &mut Command,
    ) -> io::Result<(Self, std::process::ChildStdin, std::process::ChildStdout)> {
        let mut child = command
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let input = child.stdin.take().expect("piped stdin");
        let output = child.stdout.take().expect("piped stdout");
        Ok((Self(Some(child)), input, output))
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let group = child.id() as libc::pid_t;
            // SAFETY: the unreaped child keeps this process group ID reserved.
            unsafe { libc::killpg(group, libc::SIGTERM) };
            let end = Instant::now() + GRACE;
            while !exited(group) && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(5));
            }
            // SAFETY: as above. `exited` did not reap the leader. This reaches
            // the helpers that outlived it.
            unsafe { libc::killpg(group, libc::SIGKILL) };
            let _ = child.wait();
        }
    }
}

/// Whether our child ended, leaving it unreaped.
fn exited(pid: libc::pid_t) -> bool {
    let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
    // SAFETY: info is writable, and WNOWAIT keeps the child waitable.
    let found = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            info.as_mut_ptr(),
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    // SAFETY: zeroed is a valid siginfo_t, and waitid only fills it in. With
    // no change of state the signal number stays zero.
    found != 0 || unsafe { info.assume_init() }.si_signo != 0
}

/// Feed stdout, and stderr with `errors`, to `sink` until it returns `false`, the tool ends, `until`
/// passes (`TimedOut`) or `cancelled` is true (`ConnectionAborted`).
pub fn run_piped(
    command: &mut Command,
    errors: bool,
    until: Instant,
    cancelled: &mut dyn FnMut() -> bool,
    sink: &mut dyn FnMut(&[u8]) -> bool,
) -> io::Result<Finished> {
    run_fed(command, None, errors, until, cancelled, sink)
}

/// `run_piped` for a tool that reads `input` from its stdin.
pub fn run_fed(
    command: &mut Command,
    input: Option<Vec<u8>>,
    errors: bool,
    until: Instant,
    cancelled: &mut dyn FnMut() -> bool,
    sink: &mut dyn FnMut(&[u8]) -> bool,
) -> io::Result<Finished> {
    let (mut out, into) = io::pipe()?;
    let stdin = match input {
        Some(input) => {
            let (from, mut feed) = io::pipe()?;
            // A full pipe must not stop us from reading the answer. The write
            // fails, and the thread ends, once the tool is gone.
            std::thread::spawn(move || feed.write_all(&input));
            from.into()
        }
        None => Stdio::null(),
    };
    let second = match errors {
        true => into.try_clone()?.into(),
        false => Stdio::null(),
    };
    let child = command
        .stdin(stdin)
        .stdout(into)
        .stderr(second)
        .process_group(0)
        .spawn();
    // The command keeps its ends open, and the pipe would never finish.
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut group = Group(Some(child?));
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
                    code: None,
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
                code: status.code(),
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
            false,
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
    fn a_large_input_does_not_block_the_output() {
        let run = |script: &str| {
            let mut seen = 0;
            let input = Some(vec![b'x'; 1 << 20]);
            let sink = &mut |b: &[u8]| {
                seen += b.len();
                true
            };
            let done = run_fed(
                &mut sh(script),
                input,
                false,
                soon(5000),
                &mut || false,
                sink,
            );
            (done.unwrap().success, seen)
        };
        assert_eq!(run("cat"), (true, 1 << 20));
        assert_eq!(run("exit 0"), (true, 0));
    }

    #[test]
    fn a_hung_tool_and_its_helper_die_at_the_deadline() {
        // The helper inherits stdout, so killing only the leader would block.
        let mut pid = Vec::new();
        let error = run_piped(
            &mut sh("sleep 60 & echo $!; wait"),
            false,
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
        while !crate::process_gone(pid as u32) {
            assert!(Instant::now() < end, "helper {pid} survived");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn cancelling_and_stopping_do_not_wait_for_the_tool() {
        let start = Instant::now();
        let error = run_piped(
            &mut sh("exec sleep 60"),
            false,
            soon(30_000),
            &mut || true,
            &mut |_| true,
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::ConnectionAborted);
        let done = run_piped(
            &mut sh("yes"),
            false,
            soon(30_000),
            &mut || false,
            &mut |_| false,
        )
        .unwrap();
        assert!(done.stopped);
        let closed = run_piped(
            &mut sh("exec >&-; exec sleep 60"),
            false,
            soon(200),
            &mut || false,
            &mut |_| true,
        );
        assert_eq!(closed.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn a_tool_can_clean_up_but_not_refuse_to_stop() {
        let dir = std::env::temp_dir().join(format!("term-{}", std::process::id()));
        let clean = format!(
            "trap 'echo x > {}; exit' TERM; sleep 60 & wait",
            dir.display()
        );
        let run = |script: &str| {
            run_piped(
                &mut sh(script),
                false,
                soon(300),
                &mut || false,
                &mut |_| true,
            )
        };
        assert!(run(&clean).is_err());
        assert!(std::fs::remove_file(&dir).is_ok());
        let start = Instant::now();
        assert!(run("trap '' TERM; while :; do sleep 1; done").is_err());
        assert!(start.elapsed() < Duration::from_secs(10));
        let mut both = Vec::new();
        run_piped(
            &mut sh("echo a; echo b >&2"),
            true,
            soon(5000),
            &mut || false,
            &mut |b| {
                both.extend_from_slice(b);
                true
            },
        )
        .unwrap();
        assert_eq!(both, b"a\nb\n");
    }
}
