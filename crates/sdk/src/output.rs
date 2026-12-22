//! One authenticated holder connection per reader. An observed revision
//! precedes the snapshot, so output arriving during the read wakes the next
//! wait even if the caller has not yet registered it.
use crate::{SdkError, SessionId};
use poimen_local::deadline::Connection;
use poimen_protocol::{
    HelloResponse,
    holder::{
        HolderRequest, HolderRequestBody as Req, HolderResponse, HolderResponseBody as Res,
        MAX_REVISION_WAIT_MS, WAIT_REVISION,
    },
};
use std::{
    io,
    path::Path,
    time::{Duration, Instant},
};

pub struct OutputReader {
    conn: Connection,
    next: u64,
    revisions: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum OutputMatch<T> {
    Matched { value: T, output_offset: u64 },
    Exited,
    NotMatched,
}

impl OutputReader {
    pub fn connect_until(
        socket: &Path,
        session: SessionId,
        deadline: Instant,
    ) -> Result<Self, SdkError> {
        let mut conn = Connection::connect(socket, deadline).map_err(SdkError::Io)?;
        let reply: HelloResponse<HolderResponse> = conn
            .exchange(
                &HolderRequest {
                    id: 1,
                    body: Req::Hello {
                        versions: vec![1],
                        session,
                    },
                },
                deadline,
            )
            .map_err(SdkError::Frame)?;
        if reply.response.id != 1 {
            return Err(SdkError::UnexpectedResponse(
                "holder hello id mismatch".into(),
            ));
        }
        match reply.response.body {
            Res::HelloOk { version: 1, .. } => Ok(Self {
                conn,
                next: 2,
                revisions: reply.capabilities.iter().any(|c| c == WAIT_REVISION),
            }),
            Res::Error { code, message } => Err(SdkError::Daemon { code, message }),
            _ => Err(SdkError::UnexpectedResponse("invalid holder hello".into())),
        }
    }

    fn call(&mut self, body: Req, deadline: Instant) -> Result<Res, SdkError> {
        let id = self.next;
        self.next += 1;
        let reply: HolderResponse = self
            .conn
            .exchange(&HolderRequest { id, body }, deadline)
            .map_err(SdkError::Frame)?;
        if reply.id != id {
            return Err(SdkError::UnexpectedResponse("holder id mismatch".into()));
        }
        match reply.body {
            Res::Error { code, message } => Err(SdkError::Daemon { code, message }),
            body => Ok(body),
        }
    }

    fn revision(&mut self, after: Option<u64>, deadline: Instant) -> Result<(u64, bool), SdkError> {
        loop {
            let time = deadline.saturating_duration_since(Instant::now());
            if time.is_zero() {
                return Err(SdkError::Io(io::ErrorKind::TimedOut.into()));
            }
            let timeout_ms = if after.is_some() {
                time.as_nanos()
                    .div_ceil(1_000_000)
                    .min(MAX_REVISION_WAIT_MS as u128) as u32
            } else {
                0
            };
            let Res::Revision { revision, exited } =
                self.call(Req::WaitRevision { after, timeout_ms }, deadline)?
            else {
                return Err(SdkError::UnexpectedResponse(
                    "expected output revision".into(),
                ));
            };
            if Some(revision) != after || exited {
                return Ok((revision, exited));
            }
        }
    }

    /// Check recent bytes and rendered lines immediately, then sleep until
    /// something changes. Snapshot-only reads never wait for future output.
    /// A transport timeout invalidates the connection. Reconnect before reuse.
    pub fn wait_until<T>(
        &mut self,
        deadline: Instant,
        snapshot_only: bool,
        mut find: impl FnMut(&str) -> Option<T>,
    ) -> Result<OutputMatch<T>, SdkError> {
        let mut after = None;
        loop {
            let mut exited = false;
            if self.revisions && !snapshot_only {
                let (revision, ended) = self.revision(after, deadline)?;
                after = Some(revision);
                exited = ended;
            }
            let Res::Snapshot { offset, data } = self.call(Req::Snapshot, deadline)? else {
                return Err(SdkError::UnexpectedResponse(
                    "expected recent output".into(),
                ));
            };
            let Res::Screen { screen } = self.call(Req::Screen, deadline)? else {
                return Err(SdkError::UnexpectedResponse(
                    "expected terminal screen".into(),
                ));
            };
            let raw = String::from_utf8_lossy(&data);
            let recent = raw
                .lines()
                .map(|line| line.trim_end_matches('\r'))
                .collect::<Vec<_>>()
                .join("\n");
            let visible = screen
                .lines
                .iter()
                .map(|row| {
                    row.runs
                        .iter()
                        .map(|r| r.text.as_str())
                        .collect::<String>()
                        .trim_end()
                        .to_owned()
                })
                .collect::<Vec<_>>()
                .join("\n");
            let matched = find(&format!("{recent}\n{visible}"));
            if Instant::now() >= deadline {
                return Err(SdkError::Io(io::ErrorKind::TimedOut.into()));
            }
            if let Some(value) = matched {
                return Ok(OutputMatch::Matched {
                    value,
                    output_offset: offset.saturating_add(data.len() as u64),
                });
            }
            if snapshot_only {
                return Ok(OutputMatch::NotMatched);
            }
            if exited {
                return Ok(OutputMatch::Exited);
            }
            if !self.revisions {
                std::thread::sleep(
                    Duration::from_millis(25)
                        .min(deadline.saturating_duration_since(Instant::now())),
                );
            }
        }
    }
}
