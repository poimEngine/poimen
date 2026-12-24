//! Exchange lines with an agent that runs without a terminal. Its holder keeps
//! every line until it is confirmed, so a restarted daemon continues here.
use crate::holder_client::{call, connect_and_hello};
use poimen_domain::session::SessionId;
use poimen_protocol::holder::{
    FrameKind, HolderRequestBody, HolderResponseBody, MAX_CHUNK_BYTES, MAX_REVISION_WAIT_MS,
};
use std::io;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

pub struct AgentChannel {
    stream: UnixStream,
    first: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Received {
    Frame {
        kind: FrameKind,
        /// Bytes the agent sent. `data` is empty when they were too many.
        size: u64,
        data: Vec<u8>,
    },
    /// Not sent yet.
    Pending,
    /// The agent ended before this frame.
    Ended,
}

impl AgentChannel {
    /// Fails for a session with a terminal.
    pub fn open(dir: &Path, session: SessionId) -> io::Result<Self> {
        let (mut stream, _) = connect_and_hello(dir, session)?;
        match call(&mut stream, HolderRequestBody::FrameStatus)? {
            HolderResponseBody::Frames { first_seq, .. } => Ok(Self {
                stream,
                first: first_seq,
            }),
            other => Err(unexpected(other)),
        }
    }

    /// The oldest frame not confirmed when the channel was opened.
    pub fn first_unconfirmed(&self) -> u64 {
        self.first
    }

    /// Wait for frame `seq`, at most 30 seconds.
    pub fn read(&mut self, seq: u64, wait: Duration) -> io::Result<Received> {
        let wait_ms = wait.as_millis().min(MAX_REVISION_WAIT_MS.into()) as u32;
        self.stream.set_read_timeout(Some(
            Duration::from_millis(wait_ms.into()) + Duration::from_secs(5),
        ))?;
        let mut data = Vec::new();
        loop {
            let part = HolderRequestBody::ReadFrame {
                seq,
                offset: data.len() as u64,
                wait_ms,
            };
            match call(&mut self.stream, part)? {
                HolderResponseBody::Frame {
                    kind,
                    size,
                    data: part,
                    ..
                } => {
                    let empty = part.is_empty();
                    data.extend(part);
                    if kind == FrameKind::TooLarge || data.len() as u64 == size {
                        return Ok(Received::Frame { kind, size, data });
                    }
                    if empty {
                        return Err(io::Error::other("the holder sent an incomplete frame"));
                    }
                }
                HolderResponseBody::Frames { closed: true, .. } => return Ok(Received::Ended),
                HolderResponseBody::Frames { .. } => return Ok(Received::Pending),
                other => return Err(unexpected(other)),
            }
        }
    }

    /// Release every frame up to `seq`. Store them durably before this call.
    pub fn confirm(&mut self, seq: u64) -> io::Result<()> {
        match call(&mut self.stream, HolderRequestBody::ConfirmFrames { seq })? {
            HolderResponseBody::Done => Ok(()),
            other => Err(unexpected(other)),
        }
    }

    /// Drop what is left. Nobody is going to read it, and its holder waits.
    pub fn release(&mut self) -> io::Result<()> {
        match call(&mut self.stream, HolderRequestBody::FrameStatus)? {
            HolderResponseBody::Frames { next_seq, .. } if next_seq > 1 => {
                self.confirm(next_seq - 1)
            }
            HolderResponseBody::Frames { .. } => Ok(()),
            other => Err(unexpected(other)),
        }
    }

    /// Queue one line for the agent. After a lost reply, repeat it with the same
    /// `input_seq`: `false` means that the holder already had it.
    pub fn send(&mut self, input_seq: u64, line: &[u8]) -> io::Result<bool> {
        let mut offset = 0;
        loop {
            let end = line.len().min(offset + MAX_CHUNK_BYTES);
            let part = HolderRequestBody::WriteFrame {
                input_seq,
                offset: offset as u64,
                data: line[offset..end].to_vec(),
                last: end == line.len(),
            };
            match call(&mut self.stream, part)? {
                HolderResponseBody::Done if end == line.len() => return Ok(true),
                HolderResponseBody::Done => offset = end,
                HolderResponseBody::Duplicate => return Ok(false),
                other => return Err(unexpected(other)),
            }
        }
    }
}

fn unexpected(body: HolderResponseBody) -> io::Error {
    match body {
        HolderResponseBody::Error { code, message } => {
            io::Error::other(format!("holder error ({code:?}): {message}"))
        }
        _ => io::Error::new(io::ErrorKind::InvalidData, "unexpected holder reply"),
    }
}
