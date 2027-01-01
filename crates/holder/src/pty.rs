//! A child process that this process owns, on a PTY or on plain pipes.

use crate::env::apply_pane_context;
use poimen_domain::topology::{POIMEN_ENV_VARS, PaneContext};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{ChildStderr, ChildStdin, ChildStdout, Command, Stdio};

pub type Output = Box<dyn Read + Send>;
pub type Input = Box<dyn Write + Send>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Size {
    pub rows: u16,
    pub cols: u16,
}

pub(crate) struct Pipes {
    pub stdin: ChildStdin,
    pub stdout: ChildStdout,
    pub stderr: ChildStderr,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExitInfo {
    pub code: u32,
    /// Name of the terminating signal when the child was killed by one.
    pub signal: Option<String>,
    /// POSIX signal number when the child was killed by a signal.
    pub signal_number: Option<i32>,
}

pub struct Pty {
    /// `None` when the child runs on pipes.
    master: Option<Box<dyn MasterPty + Send>>,
    child: Box<dyn Child + Send + Sync>,
    pid: u32,
}

fn io_err(e: impl std::fmt::Display) -> io::Error {
    io::Error::other(e.to_string())
}

impl Pty {
    /// Start `program` with `args` (each argument is passed as given, spaces included) on a new PTY.
    /// Returns the PTY handle plus the output reader and input writer for the master side.
    pub fn spawn(
        program: &str,
        args: &[String],
        cwd: Option<&Path>,
        size: Size,
    ) -> io::Result<(Pty, Output, Input)> {
        Self::spawn_with_context(program, args, cwd, size, None)
    }

    /// Start `program` with `args` on a new PTY, injecting authoritative `POIMEN_*` caller context
    /// variables when `context` is provided.
    pub fn spawn_with_context(
        program: &str,
        args: &[String],
        cwd: Option<&Path>,
        size: Size,
        context: Option<&PaneContext>,
    ) -> io::Result<(Pty, Output, Input)> {
        Self::spawn_with_context_and_env(program, args, cwd, size, context, &BTreeMap::new())
    }

    /// Start `program` with `args`, optional non-authoritative `extra_env`, and authoritative
    /// `POIMEN_*` caller context (which always wins over any key in `extra_env`).
    pub fn spawn_with_context_and_env(
        program: &str,
        args: &[String],
        cwd: Option<&Path>,
        size: Size,
        context: Option<&PaneContext>,
        extra_env: &BTreeMap<String, String>,
    ) -> io::Result<(Pty, Output, Input)> {
        if !poimen_domain::session::valid_environment(extra_env) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid session environment",
            ));
        }
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: size.rows,
                cols: size.cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(io_err)?;
        let mut cmd = CommandBuilder::new(program);
        if extra_env.contains_key("POIMEN_BOUND_ACCOUNT") {
            // Provider-specific auth, endpoint and profile overrides from the daemon's
            // environment must not supersede an operator-reviewed local account.
            cmd.env_clear();
            for (key, value) in poimen_domain::session::bound_process_environment() {
                cmd.env(key, value);
            }
        }
        cmd.args(args);
        if let Some(dir) = cwd {
            cmd.cwd(dir);
        }
        // The holder owns an xterm-256color / TrueColor VT emulator; avoid inheriting TERM=dumb
        // from detached daemon environments so prompts, vim, and agents work out of the box.
        let needs_term = std::env::var("TERM")
            .map(|t| t.is_empty() || t == "dumb")
            .unwrap_or(true);
        if needs_term {
            cmd.env("TERM", "xterm-256color");
        }
        if std::env::var_os("COLORTERM").is_none() {
            cmd.env("COLORTERM", "truecolor");
        }
        // Apply caller-supplied metadata env (e.g. POIMEN_ROLE, POIMEN_SKILLS_DIR),
        // refusing to overwrite authoritative topology variables.
        for (k, v) in extra_env {
            if !k.is_empty() && !POIMEN_ENV_VARS.contains(&k.as_str()) {
                cmd.env(k, v);
            }
        }
        if let Some(ctx) = context {
            apply_pane_context(&mut cmd, ctx);
        }
        // Acquire both descriptors before running any user code.
        let reader = pair.master.try_clone_reader().map_err(io_err)?;
        let writer = pair.master.take_writer().map_err(io_err)?;
        let mut child = pair.slave.spawn_command(cmd).map_err(io_err)?;
        drop(pair.slave);
        let Some(pid) = child.process_id() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io_err("child has no pid"));
        };
        Ok((
            Pty {
                master: Some(pair.master),
                child,
                pid,
            },
            reader,
            writer,
        ))
    }

    /// Start `program` without a terminal. Like a PTY child it leads its own
    /// session, so the same process scope finds and stops its descendants.
    pub(crate) fn spawn_piped(
        program: &str,
        args: &[String],
        cwd: Option<&Path>,
        context: Option<&PaneContext>,
        extra_env: &BTreeMap<String, String>,
    ) -> io::Result<(Pty, Pipes)> {
        use std::os::unix::process::CommandExt;
        if !poimen_domain::session::valid_environment(extra_env) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid session environment",
            ));
        }
        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        for (key, value) in extra_env {
            if !POIMEN_ENV_VARS.contains(&key.as_str()) {
                cmd.env(key, value);
            }
        }
        if let Some(ctx) = context {
            for name in POIMEN_ENV_VARS {
                cmd.env_remove(name);
            }
            cmd.envs(ctx.to_env_pairs());
        }
        // SAFETY: setsid is async-signal-safe and touches no memory.
        unsafe {
            cmd.pre_exec(|| match libc::setsid() {
                -1 => Err(io::Error::last_os_error()),
                _ => Ok(()),
            })
        };
        let mut child = cmd.spawn()?;
        let missing = || io::Error::other("missing agent pipe");
        let pipes = Pipes {
            stdin: child.stdin.take().ok_or_else(missing)?,
            stdout: child.stdout.take().ok_or_else(missing)?,
            stderr: child.stderr.take().ok_or_else(missing)?,
        };
        let pid = child.id();
        let pty = Pty {
            master: None,
            child: Box::new(child),
            pid,
        };
        Ok((pty, pipes))
    }

    fn terminal(&self) -> io::Result<&(dyn MasterPty + Send)> {
        self.master
            .as_deref()
            .ok_or_else(|| io::Error::other("the session has no terminal"))
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Change the terminal size through the master side; the child receives SIGWINCH.
    pub fn resize(&self, size: Size) -> io::Result<()> {
        self.terminal()?
            .resize(PtySize {
                rows: size.rows,
                cols: size.cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(io_err)
    }

    pub fn size(&self) -> io::Result<Size> {
        let s = self.terminal()?.get_size().map_err(io_err)?;
        Ok(Size {
            rows: s.rows,
            cols: s.cols,
        })
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitInfo>> {
        #[cfg(unix)]
        if let Some(child) =
            (&mut *self.child as &mut dyn Child).downcast_mut::<std::process::Child>()
        {
            use std::os::unix::process::ExitStatusExt;
            return Ok(child.try_wait()?.map(|raw| {
                let signal_number = raw.signal();
                let s = portable_pty::ExitStatus::from(raw);
                ExitInfo {
                    code: s.exit_code(),
                    signal: s.signal().map(str::to_owned),
                    signal_number,
                }
            }));
        }
        Ok(self.child.try_wait()?.map(|s| ExitInfo {
            code: s.exit_code(),
            signal: s.signal().map(str::to_owned),
            signal_number: None,
        }))
    }

    /// Ask the direct child to end. Descendants are not handled here (see cleanup by session).
    pub fn kill(&mut self) -> io::Result<()> {
        self.child.kill()
    }
}

/// The portable-pty reader and writer are dup'd from this master. Setting
/// O_NONBLOCK here changes both, only for the holder's multiplexed path.
pub(crate) struct Readiness(std::os::fd::OwnedFd);

impl Pty {
    pub(crate) fn nonblocking(&self) -> io::Result<Readiness> {
        use std::os::fd::BorrowedFd;
        let fd = self
            .terminal()?
            .as_raw_fd()
            .ok_or_else(|| io::Error::other("missing PTY descriptor"))?;
        // SAFETY: the live master owns fd throughout the borrow. Duplicate it
        // so the polling workers cannot observe a recycled descriptor.
        Readiness::of(unsafe { BorrowedFd::borrow_raw(fd) })
    }
}

impl Readiness {
    /// Make `fd` nonblocking, together with every duplicate of it.
    pub(crate) fn of(fd: std::os::fd::BorrowedFd<'_>) -> io::Result<Readiness> {
        use std::os::fd::AsRawFd;
        let owned = fd.try_clone_to_owned()?;
        let fd = fd.as_raw_fd();
        // SAFETY: F_GETFL takes only this live descriptor. F_SETFL takes integer flags.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Readiness(owned))
    }

    pub(crate) fn wait(&self, events: libc::c_short) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        let mut poll = libc::pollfd {
            fd: self.0.as_raw_fd(),
            events,
            revents: 0,
        };
        // SAFETY: poll points to a single writable record for our owned fd.
        if unsafe { libc::poll(&mut poll, 1, 250) } < 0 {
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
        Ok(())
    }
}
