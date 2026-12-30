//! The watching side of a terminal on another machine, for a local client (the CLI, the TUI).
//!
//! The client asks the daemon for a one-use ticket (`RequestBody::TerminalTicket`), takes it to the
//! network helper's client door, and from there the stream is `poimen_protocol::terminal` messages
//! to the other machine and back. This module is the small piece every client needs: open the
//! stream, send keys and sizes, and turn a refusal into words.
use poimen_protocol::netd::ClientHello;
use poimen_protocol::terminal::{FromHost, Listed, MAX_CHUNK_BYTES, Mode, Refusal, ToHost};
use poimen_protocol::{read_frame, write_frame};
use std::io;
use std::os::unix::net::UnixStream;
use std::time::Duration;

/// How long the other machine has to answer the first message (dialing may take a few seconds).
const OPEN_TIMEOUT: Duration = Duration::from_secs(15);

/// What the other machine said when it opened the terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Opened {
    pub mode: Mode,
    pub cols: u16,
    pub rows: u16,
}

/// The sending half. The receiving half is the `UnixStream` that `connect` returns: read
/// `FromHost` frames from it.
pub struct Remote {
    writer: UnixStream,
}

/// A refusal in words a person can act on.
pub fn refusal_text(reason: Refusal) -> &'static str {
    match reason {
        Refusal::NoAccess => "no such terminal on that machine, or you have no access to it",
        Refusal::ReadOnly => "that machine only lets you watch this terminal, not type in it",
        Refusal::TooMany => "you already have the most terminals open on that machine",
        Refusal::Malformed => "the request was not valid",
    }
}

impl Remote {
    /// Open `target` on the machine the ticket is for. Returns the sending half, what the other
    /// machine granted, and the stream to read from.
    pub fn connect(
        door: &str,
        ticket: &str,
        target: &str,
        mode: Mode,
        cols: u16,
        rows: u16,
    ) -> Result<(Self, Opened, UnixStream), String> {
        let mut stream = UnixStream::connect(door)
            .map_err(|e| format!("cannot reach the network helper at {door}: {e}"))?;
        write_frame(
            &mut stream,
            &ClientHello {
                ticket: ticket.to_owned(),
                kind: Default::default(),
            },
        )
        .map_err(|e| format!("cannot start the terminal: {e:?}"))?;
        Self::open(stream, target, mode, cols, rows)
    }

    /// Open `target` on a stream that already leads to the other side, such as an external
    /// client's connection (P60).
    pub fn open(
        mut stream: UnixStream,
        target: &str,
        mode: Mode,
        cols: u16,
        rows: u16,
    ) -> Result<(Self, Opened, UnixStream), String> {
        write_frame(
            &mut stream,
            &ToHost::Open {
                target: target.to_owned(),
                mode,
                cols,
                rows,
            },
        )
        .map_err(|e| format!("cannot start the terminal: {e:?}"))?;
        let mut reader = stream
            .try_clone()
            .map_err(|e| format!("cannot start the terminal: {e}"))?;
        let _ = reader.set_read_timeout(Some(OPEN_TIMEOUT));
        let answer = read_frame::<_, FromHost>(&mut reader);
        let _ = reader.set_read_timeout(None);
        match answer {
            Ok(FromHost::Opened { mode, cols, rows }) => {
                Ok((Self { writer: stream }, Opened { mode, cols, rows }, reader))
            }
            Ok(FromHost::Refused { reason }) => Err(refusal_text(reason).to_string()),
            Ok(FromHost::Closed { .. } | FromHost::Output { .. } | FromHost::Listing { .. }) => {
                Err("the other machine answered out of turn".into())
            }
            // Nothing came back: the ticket was not accepted, or the machine could not be reached.
            Err(_) => Err(
                "could not reach that machine (is it online, and does it list this one?)".into(),
            ),
        }
    }

    /// Ask the machine the ticket is for which terminals this one may open there. One question,
    /// one answer; nothing stays open.
    pub fn list(door: &str, ticket: &str) -> Result<Vec<Listed>, String> {
        let mut stream = UnixStream::connect(door)
            .map_err(|e| format!("cannot reach the network helper at {door}: {e}"))?;
        let ask = |e: poimen_protocol::FrameError| format!("cannot ask that machine: {e:?}");
        write_frame(
            &mut stream,
            &ClientHello {
                ticket: ticket.to_owned(),
                kind: Default::default(),
            },
        )
        .map_err(ask)?;
        Self::list_on(stream)
    }

    /// Ask on a stream that already leads to the other side.
    pub fn list_on(mut stream: UnixStream) -> Result<Vec<Listed>, String> {
        let ask = |e: poimen_protocol::FrameError| format!("cannot ask that machine: {e:?}");
        write_frame(&mut stream, &ToHost::List {}).map_err(ask)?;
        let _ = stream.set_read_timeout(Some(OPEN_TIMEOUT));
        match read_frame::<_, FromHost>(&mut stream) {
            Ok(FromHost::Listing { terminals }) => Ok(terminals),
            Ok(_) => Err("the other machine answered out of turn".into()),
            Err(_) => Err(
                "could not reach that machine (is it online, and does it list this one?)".into(),
            ),
        }
    }

    /// Send keys, in chunks the other side accepts.
    pub fn input(&mut self, data: &[u8]) -> io::Result<()> {
        for chunk in data.chunks(MAX_CHUNK_BYTES) {
            self.send(&ToHost::Input {
                data: chunk.to_vec(),
            })?;
        }
        Ok(())
    }

    pub fn resize(&mut self, cols: u16, rows: u16) -> io::Result<()> {
        self.send(&ToHost::Resize { cols, rows })
    }

    /// Leave. The terminal keeps running on the other machine.
    pub fn close(&mut self) {
        let _ = self.send(&ToHost::Close {});
        let _ = self.writer.shutdown(std::net::Shutdown::Write);
    }

    fn send(&mut self, message: &ToHost) -> io::Result<()> {
        write_frame(&mut self.writer, message)
            .map_err(|e| io::Error::new(io::ErrorKind::BrokenPipe, format!("{e:?}")))
    }
}
