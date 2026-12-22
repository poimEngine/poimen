//! A child process running on a PTY that this process owns.

use crate::env::apply_pane_context;
use poimen_domain::topology::{POIMEN_ENV_VARS, PaneContext};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::path::Path;

pub type Output = Box<dyn Read + Send>;
pub type Input = Box<dyn Write + Send>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Size {
    pub rows: u16,
    pub cols: u16,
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
    master: Box<dyn MasterPty + Send>,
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
        let child = pair.slave.spawn_command(cmd).map_err(io_err)?;
        // The holder must not keep the slave side open, or the master never sees EOF.
        drop(pair.slave);
        let pid = child
            .process_id()
            .ok_or_else(|| io_err("child has no pid"))?;
        let reader = pair.master.try_clone_reader().map_err(io_err)?;
        let writer = pair.master.take_writer().map_err(io_err)?;
        Ok((
            Pty {
                master: pair.master,
                child,
                pid,
            },
            reader,
            writer,
        ))
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Change the terminal size through the master side; the child receives SIGWINCH.
    pub fn resize(&self, size: Size) -> io::Result<()> {
        self.master
            .resize(PtySize {
                rows: size.rows,
                cols: size.cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(io_err)
    }

    pub fn size(&self) -> io::Result<Size> {
        let s = self.master.get_size().map_err(io_err)?;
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
