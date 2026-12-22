//! Admission and revocation share a short critical section with **nonblocking**
//! writes. The only wait for the PTY occurs outside that critical section.
use super::{Shared, error, lock};
use crate::{
    access::InputGate,
    input::OrderedInputWriter,
    pty::{Input, Readiness},
};
use poimen_protocol::{ErrorCode, holder::HolderResponseBody as Response};
use std::io;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

#[derive(Default)]
pub(super) struct Ingress {
    inner: Mutex<Pending>,
    ready: Condvar,
}

#[derive(Default)]
struct Pending {
    gate: InputGate,
    queue: OrderedInputWriter,
    closed: bool,
    last_seq: u64,
}

impl Ingress {
    pub(super) fn last_seq(&self) -> u64 {
        lock(&self.inner).last_seq
    }
    pub(super) fn grant(&self, id: String, role: poimen_protocol::holder::HolderRole) -> bool {
        lock(&self.inner).gate.grant(id, role)
    }
    pub(super) fn revoke(&self, id: &str) {
        let mut state = lock(&self.inner);
        state.gate.revoke(id);
        state.queue.cancel_grant(id);
    }
    pub(super) fn close(&self) {
        lock(&self.inner).closed = true;
        self.ready.notify_one();
    }
    pub(super) fn submit(
        &self,
        seq: Option<u64>,
        data: Vec<u8>,
        grant: Option<String>,
    ) -> Response {
        let mut state = lock(&self.inner);
        if state.closed {
            return error(ErrorCode::InvalidState, "the child has ended");
        }
        if seq == Some(0) {
            return error(ErrorCode::InvalidRequest, "input_seq must be at least 1");
        }
        if grant.is_some()
            && let Err(reason) = state.gate.check_write(grant.as_deref())
        {
            return error(ErrorCode::PermissionDenied, reason.to_string());
        }
        if seq.is_some_and(|s| s <= state.last_seq) {
            return Response::Duplicate;
        }
        // Cap metadata as well as payloads, with independent space for VT.
        if state.queue.pending_chunks(seq.is_none()) >= 4096 {
            return error(
                ErrorCode::ResourceCapacity,
                "too many pending input records",
            );
        }
        let queued = if seq.is_some() {
            state.queue.enqueue_authorized(data, grant)
        } else {
            state.queue.enqueue_vt_reply(data)
        };
        if queued.is_err() {
            return error(ErrorCode::ResourceCapacity, "PTY input budget exhausted");
        }
        if let Some(seq) = seq {
            state.last_seq = seq;
        }
        self.ready.notify_one();
        Response::Done
    }
}

pub(super) fn start(
    shared: Arc<Shared>,
    mut sink: Input,
    readiness: Arc<Readiness>,
) -> io::Result<thread::JoinHandle<()>> {
    thread::Builder::new().spawn(move || {
        let ingress = &shared.input;
        loop {
            let result = {
                let mut pending = lock(&ingress.inner);
                while !pending.closed
                    && pending.queue.user_queued_bytes() == 0
                    && pending.queue.reply_queued_bytes() == 0
                {
                    pending = ingress
                        .ready
                        .wait(pending)
                        .unwrap_or_else(|e| e.into_inner());
                }
                if pending.closed {
                    return;
                }
                // Revocation deletes every queued suffix for its grant under
                // this same mutex, so nothing can pass a completed revocation.
                pending.queue.flush_step(&mut sink, 16 * 1024)
            };
            match result {
                Ok(0) => break,
                Ok(_) => continue,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if readiness.wait(libc::POLLOUT).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        ingress.close();
    })
}
