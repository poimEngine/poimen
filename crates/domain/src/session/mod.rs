//! A session is one running shell or agent process owned by one user.
//!
//! Three things end or change a session and they are kept apart:
//! the process exits on its own, a client asks to terminate it, or a client detaches.
//! Detaching never changes the lifecycle state.

mod id;
mod state;

pub use id::{ClientId, Owner, ParseIdError, SessionId};
pub use state::{Event, ExitStatus, InvalidTransition, State};

use std::collections::BTreeSet;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    id: SessionId,
    owner: Owner,
    state: State,
    attached: BTreeSet<ClientId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachError {
    /// Only a running session accepts clients.
    NotRunning(State),
    AlreadyAttached(ClientId),
}

impl Session {
    pub fn new(id: SessionId, owner: Owner) -> Self {
        Self {
            id,
            owner,
            state: State::Starting,
            attached: BTreeSet::new(),
        }
    }

    pub fn id(&self) -> SessionId {
        self.id
    }

    pub fn owner(&self) -> Owner {
        self.owner
    }

    pub fn state(&self) -> &State {
        &self.state
    }

    pub fn attached(&self) -> impl Iterator<Item = ClientId> + '_ {
        self.attached.iter().copied()
    }

    /// Apply a lifecycle event. On error the session is unchanged.
    pub fn apply(&mut self, event: Event) -> Result<(), InvalidTransition> {
        self.state = self.state.next(event)?;
        Ok(())
    }

    pub fn attach(&mut self, client: ClientId) -> Result<(), AttachError> {
        if self.state != State::Running {
            return Err(AttachError::NotRunning(self.state.clone()));
        }
        if !self.attached.insert(client) {
            return Err(AttachError::AlreadyAttached(client));
        }
        Ok(())
    }

    /// Detach a client. Returns whether it was attached. Never changes the lifecycle state.
    pub fn detach(&mut self, client: ClientId) -> bool {
        self.attached.remove(&client)
    }
}

/// Base process environment for an isolated provider profile. Catalog probes and launched
/// workers must agree on the account even when the daemon inherited provider overrides.
pub fn bound_process_environment() -> impl Iterator<Item = (&'static str, std::ffi::OsString)> {
    [
        "HOME",
        "USER",
        "LOGNAME",
        "PATH",
        "LANG",
        "LC_ALL",
        "TERM",
        "COLORTERM",
        "TMPDIR",
        "XDG_CONFIG_HOME",
        "XDG_STATE_HOME",
        "XDG_RUNTIME_DIR",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
    ]
    .into_iter()
    .filter_map(|key| std::env::var_os(key).map(|value| (key, value)))
}

/// Check Unix environment syntax without copying keys or values into errors.
pub fn valid_environment(env: &std::collections::BTreeMap<String, String>) -> bool {
    env.iter()
        .all(|(key, value)| !key.is_empty() && !key.contains(['=', '\0']) && !value.contains('\0'))
}
