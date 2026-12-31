//! The structured channel of a session without a terminal.
use super::{Shared, error, lock};
use crate::input::USER_INPUT_BUDGET_BYTES;
use crate::journal::Journal;
use poimen_protocol::{ErrorCode, holder::*};
use std::io;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

// The newline that ends the message takes one more byte of the queue.
const _: () = assert!(MAX_INPUT_FRAME_BYTES < USER_INPUT_BUDGET_BYTES);

struct Inner {
    journal: Journal,
    /// The agent's output ended and everything it sent is in the journal.
    closed: bool,
    waiters: usize,
}

pub(super) struct Frames {
    inner: Mutex<Inner>,
    changed: Condvar,
}

impl Frames {
    pub(super) fn create(dir: &Path, queued_bytes: Option<u64>) -> io::Result<Self> {
        Ok(Self {
            inner: Mutex::new(Inner {
                journal: Journal::create(dir, queued_bytes)?,
                closed: false,
                waiters: 0,
            }),
            changed: Condvar::new(),
        })
    }

    fn pause<'a>(&self, inner: MutexGuard<'a, Inner>, limit: Duration) -> MutexGuard<'a, Inner> {
        self.changed
            .wait_timeout(inner, limit)
            .unwrap_or_else(|e| e.into_inner())
            .0
    }

    /// Keep all of `data`. Waiting here stops reading, so the agent waits too.
    pub(super) fn append(&self, shared: &Shared, mut data: &[u8]) {
        let mut inner = lock(&self.inner);
        loop {
            let taken = inner.journal.append(data);
            data = &data[taken..];
            self.changed.notify_all();
            if data.is_empty() || shared.shutdown.load(Ordering::Acquire) {
                return;
            }
            // A confirmation wakes it. Retry anyway: disk space returns alone.
            inner = self.pause(inner, Duration::from_millis(250));
        }
    }

    pub(super) fn close(&self) {
        let mut inner = lock(&self.inner);
        inner.journal.finish();
        inner.closed = true;
        self.changed.notify_all();
    }

    /// Nothing is left that only this process knows.
    pub(super) fn drained(&self) -> bool {
        let inner = lock(&self.inner);
        inner.closed && inner.journal.first_seq() == inner.journal.next_seq()
    }

    pub(super) fn status(&self) -> HolderResponseBody {
        report(&lock(&self.inner))
    }

    pub(super) fn confirm(&self, seq: u64) -> HolderResponseBody {
        let mut inner = lock(&self.inner);
        if !inner.journal.confirm(seq) {
            return error(ErrorCode::InvalidRequest, "that frame was never sent");
        }
        self.changed.notify_all();
        HolderResponseBody::Done
    }

    pub(super) fn read(
        &self,
        conn: &UnixStream,
        seq: u64,
        offset: u64,
        wait_ms: u32,
    ) -> HolderResponseBody {
        if wait_ms > MAX_REVISION_WAIT_MS {
            return error(ErrorCode::InvalidRequest, "frame wait too long");
        }
        let deadline = Instant::now() + Duration::from_millis(wait_ms.into());
        let mut inner = lock(&self.inner);
        if inner.waiters >= 64 {
            return error(ErrorCode::ResourceCapacity, "too many frame waits");
        }
        inner.waiters += 1;
        let body = loop {
            match inner.journal.read(seq, offset, MAX_CHUNK_BYTES) {
                Ok(Some((kind, size, data))) => {
                    break HolderResponseBody::Frame {
                        seq,
                        kind,
                        size,
                        offset,
                        data,
                    };
                }
                Ok(None) => {}
                Err(e) => {
                    let code = match e.kind() {
                        io::ErrorKind::NotFound | io::ErrorKind::InvalidInput => {
                            ErrorCode::InvalidRequest
                        }
                        _ => ErrorCode::Internal,
                    };
                    break error(code, e.to_string());
                }
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if inner.closed || left.is_zero() || poimen_local::disconnected(conn).unwrap_or(true) {
                break report(&inner);
            }
            inner = self.pause(inner, left.min(Duration::from_millis(100)));
        };
        inner.waiters -= 1;
        body
    }
}

fn report(inner: &Inner) -> HolderResponseBody {
    HolderResponseBody::Frames {
        first_seq: inner.journal.first_seq(),
        next_seq: inner.journal.next_seq(),
        pending_bytes: inner.journal.pending_bytes(),
        stall: inner.journal.stall,
        closed: inner.closed,
    }
}

/// A message to the agent that arrives in parts. It belongs to one connection,
/// so a client that dies in the middle leaves nothing behind.
#[derive(Default)]
pub(super) struct Draft {
    seq: u64,
    data: Vec<u8>,
}

impl Draft {
    pub(super) fn add(
        &mut self,
        shared: &Shared,
        seq: u64,
        offset: u64,
        data: Vec<u8>,
        last: bool,
    ) -> HolderResponseBody {
        if offset == 0 {
            self.seq = seq;
            self.data = Vec::new();
        }
        if seq != self.seq || offset != self.data.len() as u64 {
            return error(ErrorCode::InvalidRequest, "frame parts out of order");
        }
        if self.data.len() + data.len() > MAX_INPUT_FRAME_BYTES {
            self.data = Vec::new();
            return error(ErrorCode::FrameTooLarge, "message to the agent too large");
        }
        if data.contains(&b'\n') {
            self.data = Vec::new();
            return error(ErrorCode::InvalidRequest, "a frame is a single line");
        }
        self.data.extend(data);
        if !last {
            return HolderResponseBody::Done;
        }
        let mut line = std::mem::take(&mut self.data);
        if line.is_empty() {
            return error(ErrorCode::InvalidRequest, "empty frame");
        }
        line.push(b'\n');
        shared.input.submit(Some(seq), line, None)
    }
}
