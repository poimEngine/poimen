/// How the direct child process ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitStatus {
    Code(i32),
    Signal(i32),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    Starting,
    Running,
    /// A client asked to terminate; waiting for the process to end.
    Stopping,
    /// The process ended on its own.
    Exited(ExitStatus),
    /// The process ended after an explicit termination request.
    Terminated(ExitStatus),
    /// Startup failed or the holder disappeared without reporting an exit status.
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    Started,
    StartFailed,
    HolderLost,
    ProcessExited(ExitStatus),
    TerminateRequested,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidTransition {
    pub from: State,
    pub event: Event,
}

impl State {
    pub fn is_final(&self) -> bool {
        matches!(
            self,
            State::Exited(_) | State::Terminated(_) | State::Failed
        )
    }

    /// The state after `event`, or an error that leaves the caller's state untouched.
    pub fn next(&self, event: Event) -> Result<State, InvalidTransition> {
        use Event::*;
        use State::*;
        match (self, event) {
            (Starting, Started) => Ok(Running),
            (Starting, StartFailed) => Ok(Failed),
            (Running | Stopping, HolderLost) => Ok(Failed),
            (Running, ProcessExited(s)) => Ok(Exited(s)),
            (Running, TerminateRequested) => Ok(Stopping),
            (Stopping, ProcessExited(s)) => Ok(Terminated(s)),
            // Asking twice is harmless.
            (Stopping, TerminateRequested) => Ok(Stopping),
            _ => Err(InvalidTransition {
                from: self.clone(),
                event,
            }),
        }
    }
}
