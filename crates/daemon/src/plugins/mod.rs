//! One process per plugin, and the supervisor that stops it (#176).
//!
//! The process is this same binary as `poimen plugin-host`, with a private socket as its standard
//! input. Lua limits its own memory; time is measured here, from outside, so a slow native
//! function is cut as well as a loop. Any failure stops the plugin for good and keeps the cause:
//! starting it again is the operator's decision (#178).
//!
//! [`Subscription`] turns the local session changes into events for one plugin (#177). The daemon
//! only starts what the operator approved: see `server/plugins.rs` (#178).

mod events;
mod runtime;

pub use events::{MAX_PENDING, Subscription};
pub use runtime::run_host;

use poimen_config::plugins::{Permission, Plugin};
use poimen_local::deadline::Timed;
use poimen_protocol::{FrameError, read_frame, write_frame};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::io::{self, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// For a notice and for an error: both are the plugin's own words.
const MAX_TEXT_CHARS: usize = 256;

/// Wall-clock limits. The defaults are the ones in the specification (A34).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub start: Duration,
    pub call: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            start: Duration::from_millis(500),
            call: Duration::from_millis(50),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ToHost {
    /// Followed by `code_len` bytes of source, outside the frame: 64 KiB of source escaped as
    /// JSON does not fit in one.
    Start { id: String, code_len: u32 },
    Call {
        event: String,
        payload: serde_json::Value,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum FromHost {
    /// The start or the last call finished, perhaps with a notice for the operator.
    Done {
        notice: Option<String>,
    },
    Memory,
    Failed {
        reason: String,
    },
}

/// Why a plugin is stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// The process could not be started.
    Spawn(String),
    StartTimeout,
    CallTimeout,
    Memory,
    /// An error of the plugin's own code, as short plain text.
    Plugin(String),
    /// The process ended or broke the channel.
    Exited,
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Spawn(e) => write!(f, "could not start the plugin process: {e}"),
            Self::StartTimeout => f.write_str("the plugin took too long to start"),
            Self::CallTimeout => f.write_str("the plugin took too long to handle an event"),
            Self::Memory => f.write_str("the plugin went over its memory limit"),
            Self::Plugin(e) => write!(f, "plugin error: {e}"),
            Self::Exited => f.write_str("the plugin process ended unexpectedly"),
        }
    }
}

impl std::error::Error for Failure {}

/// A running plugin, or the reason it stopped. Dropping it ends the process.
#[derive(Debug)]
pub struct Host {
    child: Child,
    channel: UnixStream,
    limits: Limits,
    may_notify: bool,
    failure: Option<Failure>,
}

impl Host {
    /// Start `plugin` with `program`, the absolute path of a `poimen` binary. This runs the text
    /// that was validated and reads no file. The caller must have checked the operator's approval.
    pub fn start(program: &Path, plugin: &Plugin, limits: Limits) -> Result<Self, Failure> {
        let deadline = Instant::now() + limits.start;
        let spawn = || -> io::Result<(Child, UnixStream)> {
            let (ours, theirs) = UnixStream::pair()?;
            ours.set_nonblocking(true)?;
            let child = Command::new(program)
                .arg("plugin-host")
                .env_clear()
                .current_dir("/")
                .stdin(Stdio::from(OwnedFd::from(theirs)))
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()?;
            Ok((child, ours))
        };
        let (child, channel) = spawn().map_err(|e| Failure::Spawn(e.to_string()))?;
        let mut host = Self {
            child,
            channel,
            limits,
            may_notify: plugin.permissions.contains(&Permission::UiNotify),
            failure: None,
        };
        host.exchange(deadline, Failure::StartTimeout, |io| send_start(io, plugin))?;
        Ok(host)
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn failure(&self) -> Option<&Failure> {
        self.failure.as_ref()
    }

    /// Notice a process that ended by itself between two events.
    pub fn check(&mut self) -> Option<&Failure> {
        if self.failure.is_none() && !matches!(self.child.try_wait(), Ok(None)) {
            self.failure = Some(Failure::Exited);
        }
        self.failure.as_ref()
    }

    /// Give one event to the plugin and wait until it has handled it. The answer is the notice it
    /// asked to show, as short plain text.
    pub fn call(
        &mut self,
        event: &str,
        payload: &serde_json::Value,
    ) -> Result<Option<String>, Failure> {
        if let Some(failure) = &self.failure {
            return Err(failure.clone());
        }
        let message = ToHost::Call {
            event: event.to_owned(),
            payload: payload.clone(),
        };
        let deadline = Instant::now() + self.limits.call;
        self.exchange(deadline, Failure::CallTimeout, |io| {
            write_frame(io, &message)
        })
    }

    fn exchange(
        &mut self,
        deadline: Instant,
        late: Failure,
        send: impl FnOnce(&mut Timed<'_>) -> Result<(), FrameError>,
    ) -> Result<Option<String>, Failure> {
        let mut io = Timed {
            socket: &self.channel,
            deadline,
        };
        let failure = match send(&mut io).and_then(|()| read_frame(&mut io)) {
            Ok(FromHost::Done { notice: Some(_) }) if !self.may_notify => {
                Failure::Plugin("it does not have the ui.notify permission".into())
            }
            Ok(FromHost::Done { notice }) => {
                return Ok(notice.map(|t| plain(&t)).filter(|t| !t.is_empty()));
            }
            Ok(FromHost::Memory) => Failure::Memory,
            Ok(FromHost::Failed { reason }) => Failure::Plugin(plain(&reason)),
            Err(FrameError::Io(e)) if e.kind() == io::ErrorKind::TimedOut => late,
            Err(_) => Failure::Exited,
        };
        self.stop();
        self.failure = Some(failure.clone());
        Err(failure)
    }

    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The first message to a `plugin-host` process.
pub fn send_start(io: &mut impl Write, plugin: &Plugin) -> Result<(), FrameError> {
    let code = plugin.code.as_bytes();
    let code_len = u32::try_from(code.len()).map_err(|_| FrameError::TooLarge(code.len()))?;
    write_frame(
        io,
        &ToHost::Start {
            id: plugin.id.clone(),
            code_len,
        },
    )?;
    io.write_all(code)?;
    Ok(())
}

/// The plugin chose this text, and it ends up in a terminal.
fn plain(text: &str) -> String {
    text.lines()
        .next()
        .unwrap_or_default()
        .chars()
        .filter(|c| {
            !c.is_control() && !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .take(MAX_TEXT_CHARS)
        .collect()
}
