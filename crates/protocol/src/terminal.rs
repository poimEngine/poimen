//! Terminals between machines: what one machine says to another to watch, and optionally type into,
//! a terminal it hosts, over a stream of its own (`ALPN`) next to the control stream. It only
//! describes messages and the decision; it opens no socket and reads no grant, so the transport
//! and the daemon decide how they are carried and enforced.
//!
//! Rules this contract fixes before any code serves it:
//! - A terminal is never part of the read-only operations (`crate::peer::PEER_CAPABILITIES`): a
//!   peer sees a terminal's output only with an explicit grant of [`Access`], and may type only
//!   with `Access::Write`. `Observe` can never type, however the request is worded ([`decide`]).
//! - A machine with no access and a terminal that does not exist get the same refusal
//!   ([`Refusal::NoAccess`]), so a peer cannot probe for what exists.
//! - Access can be taken back while a stream is open: the host closes it with the reason
//!   ([`CloseReason`]) and does not wait for the peer to agree.
//! - Everything is bounded: the size of a terminal, the bytes of one message, and how many
//!   terminals a peer holds open.
use serde::{Deserialize, Serialize};

/// The protocol name of the terminal stream, distinct from the control stream's.
pub const ALPN: &str = "poimen/terminal/v1";
/// Terminals one peer may hold open at once on this machine.
pub const MAX_OPEN_PER_PEER: usize = 4;
/// Largest terminal either side may ask for, in columns and rows.
pub const MAX_COLS: u16 = 500;
pub const MAX_ROWS: u16 = 200;
/// Largest chunk of terminal bytes in one message (the same as the local holder's).
pub const MAX_CHUNK_BYTES: usize = crate::holder::MAX_CHUNK_BYTES;
/// Most terminals one listing carries; the rest are left out, never cut mid-entry.
pub const MAX_LISTED: usize = 256;
/// Longest name of a terminal in `Open::target`.
const MAX_TARGET: usize = 128;

/// Terminal bytes inside JSON: standard base64, so any byte value survives.
pub(crate) mod bytes {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(b: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&STANDARD.encode(b))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        STANDARD
            .decode(String::deserialize(d)?)
            .map_err(|e| D::Error::custom(format!("invalid base64: {e}")))
    }
}

/// What the owner of a machine granted a peer over its terminals.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Access {
    /// See the output; type nothing.
    Observe,
    /// See the output and type.
    Write,
}

/// What a peer asks for when it opens a terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Observe,
    Write,
}

/// From the machine that watches to the machine that hosts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ToHost {
    /// The first message of a stream. `target` is the terminal's id as the host listed it.
    Open {
        target: String,
        mode: Mode,
        cols: u16,
        rows: u16,
    },
    /// The first message of a stream that only asks which terminals the peer may open. The host
    /// answers with one [`FromHost::Listing`] and ends the stream. (A struct variant, like `Close`.)
    List {},
    /// Keystrokes. Only honoured in `Mode::Write` with `Access::Write` still granted.
    Input {
        #[serde(with = "bytes")]
        data: Vec<u8>,
    },
    Resize {
        cols: u16,
        rows: u16,
    },
    /// The watcher is done. The terminal itself keeps running. (A struct variant, so that serde
    /// refuses unknown fields on it as on the others.)
    Close {},
}

/// From the hosting machine to the one that watches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum FromHost {
    /// The terminal is open, in the mode that was granted (never above what was asked), at its
    /// current size.
    Opened {
        mode: Mode,
        cols: u16,
        rows: u16,
    },
    /// Bytes the terminal printed. The first ones are the screen as it is now.
    Output {
        #[serde(with = "bytes")]
        data: Vec<u8>,
    },
    Refused {
        reason: Refusal,
    },
    /// The terminals the peer may open, answering [`ToHost::List`]: only those in workspaces it has
    /// access to, so an empty list tells nothing about what exists.
    Listing {
        terminals: Vec<Listed>,
    },
    /// The stream ends here, and why.
    Closed {
        reason: CloseReason,
    },
}

/// One terminal a peer may open, with where it sits on the host and what the peer may do in it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Listed {
    /// What to put in `Open::target`.
    pub target: String,
    pub workspace: String,
    pub tab: String,
    pub pane: String,
    pub access: Access,
}

/// Why a terminal was not opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Refusal {
    /// No access, or no such terminal: the same answer for both.
    NoAccess,
    /// Typing was asked for and only watching is granted.
    ReadOnly,
    /// The peer already holds [`MAX_OPEN_PER_PEER`] terminals.
    TooMany,
    /// The request is not a valid one (name, size or first message).
    Malformed,
}

/// Why an open stream ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloseReason {
    /// The program in the terminal ended.
    Exited,
    /// The peer's access to terminals was taken back.
    AccessRevoked,
    /// Typing was taken back; the peer may open the terminal again to watch.
    WriteRevoked,
    /// The peer left the network, or the host is shutting down.
    HostStopping,
    /// The peer asked to close.
    Requested,
    /// The peer broke the contract (an oversized message, or input without write access).
    Violation,
}

/// What to do with a request to open a terminal, given what the peer is granted. The mode that
/// results is never above what was asked nor above what is granted.
pub fn decide(access: Option<Access>, asked: Mode) -> Result<Mode, Refusal> {
    match (access, asked) {
        (None, _) => Err(Refusal::NoAccess),
        (Some(_), Mode::Observe) => Ok(Mode::Observe),
        (Some(Access::Write), Mode::Write) => Ok(Mode::Write),
        (Some(Access::Observe), Mode::Write) => Err(Refusal::ReadOnly),
    }
}

/// Whether a terminal of this size may be asked for.
pub fn size_ok(cols: u16, rows: u16) -> bool {
    (1..=MAX_COLS).contains(&cols) && (1..=MAX_ROWS).contains(&rows)
}

impl ToHost {
    /// The checks that need no state: the size of a terminal, the name, and the bytes of one chunk.
    /// A message that fails is a violation, not a refusal.
    pub fn check(&self) -> Result<(), Refusal> {
        match self {
            ToHost::Open {
                target, cols, rows, ..
            } => {
                let name = !target.is_empty()
                    && target.len() <= MAX_TARGET
                    && target.bytes().all(|b| {
                        b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':')
                    });
                if name && size_ok(*cols, *rows) {
                    Ok(())
                } else {
                    Err(Refusal::Malformed)
                }
            }
            ToHost::Input { data } if data.is_empty() || data.len() > MAX_CHUNK_BYTES => {
                Err(Refusal::Malformed)
            }
            ToHost::Resize { cols, rows } if !size_ok(*cols, *rows) => Err(Refusal::Malformed),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round<T: Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug>(m: T) {
        let text = serde_json::to_string(&m).unwrap();
        assert_eq!(serde_json::from_str::<T>(&text).unwrap(), m, "{text}");
    }

    #[test]
    fn every_message_survives_the_wire_and_unknown_fields_are_refused() {
        round(ToHost::Open {
            target: "term-1".into(),
            mode: Mode::Write,
            cols: 80,
            rows: 24,
        });
        round(ToHost::Input {
            data: (0..=255).collect(),
        });
        round(ToHost::Resize {
            cols: 120,
            rows: 40,
        });
        round(ToHost::Close {});
        round(ToHost::List {});
        round(FromHost::Listing {
            terminals: vec![Listed {
                target: "s1".into(),
                workspace: "w1".into(),
                tab: "t1".into(),
                pane: "p1".into(),
                access: Access::Observe,
            }],
        });
        assert!(serde_json::from_str::<ToHost>(r#"{"type":"list","extra":1}"#).is_err());
        round(FromHost::Opened {
            mode: Mode::Observe,
            cols: 80,
            rows: 24,
        });
        round(FromHost::Output {
            data: b"\x1b[31mred\x1b[0m\r\n\xff".to_vec(),
        });
        round(FromHost::Refused {
            reason: Refusal::ReadOnly,
        });
        round(FromHost::Closed {
            reason: CloseReason::WriteRevoked,
        });
        assert!(serde_json::from_str::<ToHost>(r#"{"type":"close","extra":1}"#).is_err());
        assert!(serde_json::from_str::<ToHost>(r#"{"type":"input","data":"%%%"}"#).is_err());
        assert_eq!(ALPN, "poimen/terminal/v1");
    }

    #[test]
    fn what_a_peer_gets_is_never_above_what_it_asked_or_was_granted() {
        use Access::*;
        let cases = [
            (None, Mode::Observe, Err(Refusal::NoAccess)),
            (None, Mode::Write, Err(Refusal::NoAccess)),
            (Some(Observe), Mode::Observe, Ok(Mode::Observe)),
            (Some(Observe), Mode::Write, Err(Refusal::ReadOnly)),
            (Some(Write), Mode::Observe, Ok(Mode::Observe)),
            (Some(Write), Mode::Write, Ok(Mode::Write)),
        ];
        for (access, asked, want) in cases {
            assert_eq!(decide(access, asked), want, "{access:?} {asked:?}");
        }
    }

    #[test]
    fn requests_that_break_the_bounds_are_malformed() {
        let open = |target: &str, cols, rows| ToHost::Open {
            target: target.into(),
            mode: Mode::Observe,
            cols,
            rows,
        };
        assert_eq!(open("term-1", 80, 24).check(), Ok(()));
        assert_eq!(open("term-1", MAX_COLS, MAX_ROWS).check(), Ok(()));
        for bad in [
            open("", 80, 24),
            open(&"a".repeat(129), 80, 24),
            open("../etc", 80, 24),
            open("a b", 80, 24),
            open("term-1", 0, 24),
            open("term-1", 80, MAX_ROWS + 1),
            open("term-1", MAX_COLS + 1, 24),
            ToHost::Resize { cols: 0, rows: 5 },
            ToHost::Input { data: vec![] },
            ToHost::Input {
                data: vec![0; MAX_CHUNK_BYTES + 1],
            },
        ] {
            assert_eq!(bad.check(), Err(Refusal::Malformed), "{bad:?}");
        }
        assert_eq!(
            ToHost::Input {
                data: vec![0; MAX_CHUNK_BYTES]
            }
            .check(),
            Ok(())
        );
    }

    #[test]
    fn a_full_chunk_fits_a_frame_after_base64() {
        let m = FromHost::Output {
            data: vec![0xff; MAX_CHUNK_BYTES],
        };
        assert!(serde_json::to_vec(&m).unwrap().len() <= crate::MAX_FRAME_LEN);
    }
}
