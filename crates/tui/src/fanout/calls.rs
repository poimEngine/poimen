//! The daemon calls of `:fanout`, each on its own thread so the TUI never
//! waits for them. Their answers come back as [`FanoutUpdate`]s.

use poimen_protocol::FrameError;
use poimen_protocol::v2::MAX_DEADLINE_MS;
use poimen_protocol::v2::pulls::PullDraft;
use poimen_sdk::fanout::{self, DiscardItem, FanoutInfo, Wanted};
use poimen_sdk::{ControlClient, ControlError, SdkError};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

/// A failure reads as the daemon's code and what to do about it.
pub enum FanoutUpdate {
    Listed(Result<Vec<FanoutInfo>, String>),
    /// The current record of one fan-out, after a refresh, cancel or discard.
    Info(Result<FanoutInfo, String>),
    /// After a cancel.
    Done(Result<FanoutInfo, String>),
    Started(Result<FanoutInfo, String>),
    /// The rest answer the ask whose id they carry.
    PickPreview(u64, Result<(PullDraft, String), String>),
    /// The fan-out and the pull request's URL.
    Picked(u64, Result<(FanoutInfo, String), String>),
    DiscardPreview(u64, Result<(Vec<DiscardItem>, String), String>),
    Discarded(u64, Result<FanoutInfo, String>),
}

/// How long a confirmed pick is repeated while it is being published, as in
/// `poimen fanout pick`.
const PICK_PATIENCE: Duration = Duration::from_secs(600);
const PICK_PAUSE: Duration = Duration::from_secs(2);

fn deadline() -> Instant {
    Instant::now() + Duration::from_millis(MAX_DEADLINE_MS)
}

fn connect(socket: &Path) -> Result<ControlClient, ControlError> {
    ControlClient::connect_until(socket, Instant::now() + Duration::from_secs(8))
}

/// Run `call` beside the UI and send its answer, wrapped by `wrap`.
pub fn spawn<T: Send + 'static>(
    socket: PathBuf,
    tx: Sender<FanoutUpdate>,
    wrap: impl FnOnce(Result<T, String>) -> FanoutUpdate + Send + 'static,
    call: impl FnOnce(&mut ControlClient, Instant) -> Result<T, ControlError> + Send + 'static,
) {
    std::thread::spawn(move || {
        let result = connect(&socket).and_then(|mut client| call(&mut client, deadline()));
        let _ = tx.send(wrap(result.map_err(explain)));
    });
}

/// The request ran out of time, or the publication it started still runs.
fn unfinished(error: &ControlError) -> bool {
    match error {
        ControlError::DeadlineExpired => true,
        ControlError::Rejected { code, .. } => code == "already_running",
        ControlError::Transport(SdkError::Frame(FrameError::Io(e))) => {
            matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock)
        }
        _ => false,
    }
}

/// Publish a confirmed pick. A push can outlast one request and the daemon
/// goes on with it: repeating the same confirmation finds the same pull request.
pub fn publish(
    socket: PathBuf,
    tx: Sender<FanoutUpdate>,
    fan: poimen_protocol::v2::Uuid,
    attempt: u8,
    (ask, token): (u64, String),
) {
    std::thread::spawn(move || {
        let end = Instant::now() + PICK_PATIENCE;
        let result = loop {
            let error = match connect(&socket).and_then(|mut client| {
                fanout::pick(
                    &mut client,
                    fan,
                    attempt,
                    &token,
                    Wanted::default(),
                    deadline(),
                )
            }) {
                Ok(picked) => break Ok(picked),
                Err(error) => error,
            };
            let transport = matches!(error, ControlError::Transport(_));
            if !unfinished(&error) && !transport {
                break Err(explain(error));
            }
            if !unfinished(&error) || Instant::now() + PICK_PAUSE >= end {
                break Err(
                    "deadline_expired: no answer yet, and publishing may go on. \
                           Pick it again: it finds the pull request if it was created"
                        .into(),
                );
            }
            std::thread::sleep(PICK_PAUSE);
        };
        let _ = tx.send(FanoutUpdate::Picked(ask, result));
    });
}

/// The daemon's code, then what a person can do about it.
pub fn explain(error: ControlError) -> String {
    let ControlError::Rejected { code, message } = error else {
        if matches!(error, ControlError::MissingCapability(_)) {
            return "unsupported_capability: only the operator can do this, \
                    with a daemon that supports fan-outs"
                .into();
        }
        return error.to_string();
    };
    let message = match code.as_str() {
        "fanout_base_dirty" => "commit or stash the changes of the repository first \
             (untracked files count as changes)"
            .into(),
        "not_found" => "no such fan-out or attempt".into(),
        "conflict" if message == code || message.starts_with("read the current version") => {
            "attempts still running: cancel or wait (or it changed since you looked: \
             review it again)"
                .into()
        }
        "publish_failed" => format!("not published: {message}"),
        _ => message,
    };
    format!("{code}: {message}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_show_the_code_and_a_reason() {
        let rejected = |code: &str, message: &str| ControlError::Rejected {
            code: code.into(),
            message: message.into(),
        };
        assert_eq!(
            explain(rejected("conflict", "conflict")),
            "conflict: attempts still running: cancel or wait (or it changed since you \
             looked: review it again)"
        );
        assert!(explain(rejected("fanout_base_dirty", "x")).contains("untracked files"));
        assert_eq!(
            explain(rejected("fanout_attempts", "2 to 8")),
            "fanout_attempts: 2 to 8"
        );
        assert!(unfinished(&rejected("already_running", "")));
        assert!(!unfinished(&rejected("conflict", "")));
    }
}
