//! Provider contract v1. The holder owns the process. Terminal bytes are opaque.
pub mod acp;
pub mod capabilities;
pub mod codex_login;
mod local_rpc;
pub mod native_catalog;

use serde::{Deserialize, Serialize};

pub const CONTRACT_VERSION: u8 = 1;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    Launch,
    Cancel,
    Instructions,
    StructuredOutput,
    Resume,
    Usage,
    Mcp,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Adapter {
    Simulator,
    Claude,
    /// Speaks the Agent Client Protocol on pipes. It has no terminal.
    Acp,
    Generic,
}

impl Adapter {
    /// Features actually connected by this version of Poimen.
    pub fn capabilities(self) -> &'static [Capability] {
        use Capability::*;
        match self {
            Self::Generic => &[Launch, Cancel],
            // What every agent of ACP version 1 has. The rest is never assumed.
            Self::Acp => &[Launch, Cancel, StructuredOutput],
            Self::Claude | Self::Simulator => &[Launch, Cancel, Instructions],
        }
    }

    pub fn require(self, required: &[Capability]) -> Result<(), Capability> {
        match required.iter().find(|c| !self.capabilities().contains(c)) {
            Some(missing) => Err(*missing),
            None => Ok(()),
        }
    }

    /// Build a direct exec request. Never interpolate shell syntax or prompt text.
    pub fn launch(self, program: String, mut args: Vec<String>, instructions: &str) -> Launch {
        match self {
            Self::Claude => {
                args.extend(["--append-system-prompt-file".into(), instructions.into()])
            }
            Self::Simulator => args.extend(["--instructions".into(), instructions.into()]),
            Self::Generic | Self::Acp => {}
        }
        Launch { program, args }
    }
}

#[derive(Debug, Eq, PartialEq)]
pub struct Launch {
    pub program: String,
    pub args: Vec<String>,
}

/// Input from the adapter's control channel, never decoded from the PTY.
#[derive(Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(tag = "event", rename_all = "snake_case", deny_unknown_fields)]
pub enum Event {
    Ready,
    Output { text: String },
    Completed,
    Cancelled,
    Failed { message: String },
}

#[derive(Debug, Default, Eq, PartialEq)]
pub enum State {
    #[default]
    Starting,
    Ready,
    Cancelling,
    Completed,
    Cancelled,
    Failed(String),
}

impl State {
    /// The caller forwards one cancellation to the process owner.
    pub fn cancel(&mut self) -> bool {
        if matches!(self, Self::Starting | Self::Ready) {
            *self = Self::Cancelling;
            true
        } else {
            false
        }
    }

    pub fn observe(&mut self, event: Event) -> Result<Option<String>, &'static str> {
        use State::*;
        *self = match (&*self, event) {
            (Starting, Event::Ready) => Ready,
            (Ready, Event::Output { text }) => return Ok(Some(text)),
            (Ready | Cancelling, Event::Completed) => Completed,
            (Cancelling, Event::Cancelled) => Cancelled,
            (Starting | Ready | Cancelling, Event::Failed { message }) => Failed(message),
            _ => return Err("invalid provider lifecycle transition"),
        };
        Ok(None)
    }

    /// EOF alone never reports success.
    pub fn finish(&mut self, successful_exit: bool) {
        if matches!(self, Self::Failed(_)) {
            return;
        }
        if !successful_exit || !matches!(self, Self::Completed | Self::Cancelled) {
            *self = Self::Failed("provider exited without a clean completion".into());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preflight_and_direct_argv() {
        let path = "/private/with spaces/guide.md";
        for adapter in [
            Adapter::Claude,
            Adapter::Simulator,
            Adapter::Acp,
            Adapter::Generic,
        ] {
            assert_eq!(adapter.require(&[Capability::Mcp]), Err(Capability::Mcp));
            let launch = adapter.launch("/bin/my tool".into(), vec!["a b".into()], path);
            assert_eq!(launch.program, "/bin/my tool");
            assert_eq!(launch.args[0], "a b");
            assert_eq!(
                adapter.require(&[Capability::Instructions]).is_ok(),
                launch.args.last().unwrap() == path
            );
        }
    }

    #[test]
    fn invalid_order_or_unclean_exit_never_means_completed() {
        let mut state = State::default();
        assert!(state.observe(Event::Completed).is_err());
        assert!(state.observe(Event::Cancelled).is_err());
        state.observe(Event::Ready).unwrap();
        assert!(state.observe(Event::Ready).is_err());
        assert!(state.cancel());
        assert!(!state.cancel());
        state.observe(Event::Completed).unwrap();
        assert!(state.observe(Event::Ready).is_err());
        state.finish(false);
        assert!(matches!(state, State::Failed(_)));
        let mut early = State::Starting;
        early.finish(true);
        assert!(matches!(early, State::Failed(_)));
    }
}
