//! One bounded stream per client. Capture the replay and its continuation
//! atomically, then perform every socket write outside the PTY state lock.
use super::{Shared, error, lock, reply};
use crate::output::BoundedOutputQueue;
use poimen_protocol::{
    ErrorCode, ExitInfo, FrameError,
    holder::{DrainInfo, HolderResponseBody as Response, MAX_CHUNK_BYTES},
};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

const MAX_SUBSCRIBERS: usize = 64;

#[derive(Default)]
struct Backlog {
    queue: BoundedOutputQueue,
    exit: Option<(ExitInfo, Option<DrainInfo>)>,
    cancelled: bool,
    lagged: bool,
}

#[derive(Default)]
pub(super) struct Mailbox {
    backlog: Mutex<Backlog>,
    ready: Condvar,
}

impl Mailbox {
    pub(super) fn push(&self, data: &[u8]) {
        let mut pending = lock(&self.backlog);
        if pending.cancelled || pending.lagged || pending.exit.is_some() {
            return;
        }
        pending.lagged = !pending.queue.try_append(data);
        self.ready.notify_one();
    }
    pub(super) fn exit(&self, exit: ExitInfo, drain: Option<DrainInfo>) {
        lock(&self.backlog).exit = Some((exit, drain));
        self.ready.notify_one();
    }

    fn forward(&self, w: &Mutex<UnixStream>, mut offset: u64) {
        loop {
            let frame = {
                let mut pending = lock(&self.backlog);
                loop {
                    if pending.cancelled {
                        return;
                    }
                    if pending.lagged {
                        break None;
                    }
                    if let Some(data) = pending.queue.pop_block() {
                        let start = offset;
                        offset += data.len() as u64;
                        break Some(Response::Output {
                            offset: start,
                            data,
                        });
                    }
                    if let Some((exit, drain)) = pending.exit {
                        break Some(Response::Exited { exit, drain });
                    }
                    pending = self.ready.wait(pending).unwrap_or_else(|e| e.into_inner());
                }
            };
            let Some(frame) = frame else {
                break;
            };
            let last = matches!(frame, Response::Exited { .. });
            if reply(w, 0, frame).is_err() {
                break;
            }
            if last {
                return;
            }
        }
        // Never send a discontinuous output stream. Wake the request reader
        // too, even if the client stopped reading and has sent no new input.
        let _ = lock(w).shutdown(Shutdown::Both);
    }
}

pub(super) struct Subscription<'a> {
    shared: &'a Shared,
    mailbox: Arc<Mailbox>,
    worker: Option<thread::JoinHandle<()>>,
}

impl<'a> Subscription<'a> {
    pub(super) fn open(
        shared: &'a Shared,
        w: &Arc<Mutex<UnixStream>>,
        id: u64,
        from: Option<u64>,
    ) -> Result<Option<Self>, FrameError> {
        let mailbox = Arc::new(Mailbox::default());
        let (offset, data, exit) = {
            let mut state = lock(&shared.state);
            if state.subscribers.len() >= MAX_SUBSCRIBERS {
                drop(state);
                reply(
                    w,
                    id,
                    error(ErrorCode::ResourceCapacity, "too many subscribers"),
                )?;
                return Ok(None);
            }
            let _ = state.focus();
            let next = state.next_offset();
            let offset = from.unwrap_or(next).clamp(state.ring_start, next);
            let data = state.ring[(offset - state.ring_start) as usize..].to_vec();
            if state.exit.is_none() {
                state.subscribers.push(mailbox.clone());
            }
            (offset, data, state.exit.map(|e| (e, state.drain)))
        };
        let mut sub = Self {
            shared,
            mailbox,
            worker: None,
        };
        let first_len = data.len().min(MAX_CHUNK_BYTES);
        reply(
            w,
            id,
            Response::Snapshot {
                offset,
                data: data[..first_len].to_vec(),
            },
        )?;
        for pos in (first_len..data.len()).step_by(MAX_CHUNK_BYTES) {
            let end = (pos + MAX_CHUNK_BYTES).min(data.len());
            reply(
                w,
                0,
                Response::Output {
                    offset: offset + pos as u64,
                    data: data[pos..end].to_vec(),
                },
            )?;
        }
        if let Some((exit, drain)) = exit {
            reply(w, 0, Response::Exited { exit, drain })?;
            return Ok(None);
        }
        let inbox = sub.mailbox.clone();
        let writer = w.clone();
        let next = offset + data.len() as u64;
        sub.worker = Some(thread::spawn(move || inbox.forward(&writer, next)));
        Ok(Some(sub))
    }
}

impl Drop for Subscription<'_> {
    fn drop(&mut self) {
        lock(&self.shared.state)
            .subscribers
            .retain(|s| !Arc::ptr_eq(s, &self.mailbox));
        lock(&self.mailbox.backlog).cancelled = true;
        self.mailbox.ready.notify_one();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
