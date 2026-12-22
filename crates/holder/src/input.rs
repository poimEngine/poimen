//! Single ordered PTY input writer with separate budgets for user input and VT protocol replies,
//! partial-write preservation, and clean bracketed paste cancellation (#26).

use std::collections::VecDeque;
use std::io::{self, Write};

/// Default pending byte budget for user/agent input (1 MiB).
pub const USER_INPUT_BUDGET_BYTES: usize = 1024 * 1024;

/// Reserved pending byte budget for internal VT terminal replies (64 KiB).
pub const VT_REPLY_BUDGET_BYTES: usize = 64 * 1024;

pub const BRACKETED_PASTE_START: &[u8] = b"\x1b[200~";
pub const BRACKETED_PASTE_END: &[u8] = b"\x1b[201~";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputBudgetError {
    UserBudgetExceeded {
        queued: usize,
        incoming: usize,
        max: usize,
    },
    ReplyBudgetExceeded {
        queued: usize,
        incoming: usize,
        max: usize,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Data,
    PasteStart,
    PasteBody,
    PasteEnd,
}

#[derive(Debug, Clone)]
struct PendingChunk {
    bytes: Vec<u8>,
    offset: usize,
    kind: Kind,
    grant: Option<Box<str>>,
}

impl PendingChunk {
    fn remaining(&self) -> &[u8] {
        &self.bytes[self.offset..]
    }

    fn remaining_len(&self) -> usize {
        self.bytes.len().saturating_sub(self.offset)
    }
}

/// Ordered writer with distinct byte budgets for user input vs VT protocol replies.
///
/// Protocol replies always drain ahead of new user chunks (once any in-progress partial write
/// finishes cleanly or is canceled) so saturating user input can never starve VT replies.
#[derive(Debug)]
pub struct OrderedInputWriter {
    user_budget: usize,
    reply_budget: usize,
    user_queued_bytes: usize,
    reply_queued_bytes: usize,
    user_queue: VecDeque<PendingChunk>,
    reply_queue: VecDeque<PendingChunk>,
    /// True after `BRACKETED_PASTE_START` has been written to the PTY until `BRACKETED_PASTE_END` completes.
    paste_active: bool,
}

impl Default for OrderedInputWriter {
    fn default() -> Self {
        Self::new(USER_INPUT_BUDGET_BYTES, VT_REPLY_BUDGET_BYTES)
    }
}

impl OrderedInputWriter {
    pub fn new(user_budget: usize, reply_budget: usize) -> Self {
        Self {
            user_budget: user_budget.max(1),
            reply_budget: reply_budget.max(1),
            user_queued_bytes: 0,
            reply_queued_bytes: 0,
            user_queue: VecDeque::new(),
            reply_queue: VecDeque::new(),
            paste_active: false,
        }
    }

    pub fn enqueue_user(&mut self, data: Vec<u8>) -> Result<(), InputBudgetError> {
        self.enqueue_authorized(data, None)
    }

    pub(crate) fn enqueue_authorized(
        &mut self,
        data: Vec<u8>,
        grant: Option<String>,
    ) -> Result<(), InputBudgetError> {
        if data.is_empty() {
            return Ok(());
        }
        if self.user_queued_bytes.saturating_add(data.len()) > self.user_budget {
            return Err(InputBudgetError::UserBudgetExceeded {
                queued: self.user_queued_bytes,
                incoming: data.len(),
                max: self.user_budget,
            });
        }
        self.user_queued_bytes += data.len();
        self.user_queue.push_back(PendingChunk {
            bytes: data,
            offset: 0,
            kind: Kind::Data,
            grant: grant.map(String::into_boxed_str),
        });
        Ok(())
    }

    /// Queue a framed bracketed paste (`\x1b[200~` + payload + `\x1b[201~`) split into chunks so it
    /// can be canceled midstream cleanly if needed.
    pub fn enqueue_bracketed_paste(
        &mut self,
        payload: &[u8],
        chunk_size: usize,
    ) -> Result<(), InputBudgetError> {
        let total = BRACKETED_PASTE_START.len() + payload.len() + BRACKETED_PASTE_END.len();
        if self.user_queued_bytes.saturating_add(total) > self.user_budget {
            return Err(InputBudgetError::UserBudgetExceeded {
                queued: self.user_queued_bytes,
                incoming: total,
                max: self.user_budget,
            });
        }
        let step = chunk_size.max(1);
        self.user_queued_bytes += total;
        self.user_queue.push_back(PendingChunk {
            bytes: BRACKETED_PASTE_START.to_vec(),
            offset: 0,
            kind: Kind::PasteStart,
            grant: None,
        });
        for slice in payload.chunks(step) {
            self.user_queue.push_back(PendingChunk {
                bytes: slice.to_vec(),
                offset: 0,
                kind: Kind::PasteBody,
                grant: None,
            });
        }
        self.user_queue.push_back(PendingChunk {
            bytes: BRACKETED_PASTE_END.to_vec(),
            offset: 0,
            kind: Kind::PasteEnd,
            grant: None,
        });
        Ok(())
    }

    /// Cancel an active or pending bracketed paste midstream.
    ///
    /// Drops all remaining uncommitted paste chunks and, if the opening `\x1b[200~` delimiter was
    /// already sent to the PTY, immediately enqueues `\x1b[201~` ahead of any subsequent keypresses
    /// so the terminal leaves paste mode cleanly.
    pub fn cancel_bracketed_paste(&mut self) {
        let mut partial = None;
        self.user_queue.retain(|c| {
            if c.offset > 0 && matches!(c.kind, Kind::PasteStart | Kind::PasteEnd) {
                partial = Some((c.kind, c.remaining().to_vec()));
            }
            c.kind == Kind::Data
        });
        // Finish a partially sent delimiter. Never copy a partial payload.
        let tail = match partial {
            Some((Kind::PasteStart, mut rest)) => {
                rest.extend_from_slice(BRACKETED_PASTE_END);
                rest
            }
            Some((Kind::PasteEnd, rest)) => rest,
            _ if self.paste_active => BRACKETED_PASTE_END.to_vec(),
            _ => Vec::new(),
        };
        if !tail.is_empty() {
            self.user_queue.push_front(PendingChunk {
                bytes: tail,
                offset: 0,
                kind: Kind::Data,
                grant: None,
            });
        }
        self.paste_active = false;
        self.user_queued_bytes = self
            .user_queue
            .iter()
            .map(PendingChunk::remaining_len)
            .sum();
    }

    /// The caller serializes this with each nonblocking PTY write. Bytes
    /// already committed to the kernel are outside the revocation boundary.
    pub(crate) fn cancel_grant(&mut self, id: &str) {
        self.user_queue
            .retain(|chunk| chunk.grant.as_deref() != Some(id));
        self.user_queued_bytes = self
            .user_queue
            .iter()
            .map(PendingChunk::remaining_len)
            .sum();
    }

    pub(crate) fn pending_chunks(&self, reply: bool) -> usize {
        if reply {
            self.reply_queue.len()
        } else {
            self.user_queue.len()
        }
    }

    /// Enqueue a VT protocol reply using the reserved reply budget (independent of user budget).
    pub fn enqueue_vt_reply(&mut self, data: Vec<u8>) -> Result<(), InputBudgetError> {
        if data.is_empty() {
            return Ok(());
        }
        if self.reply_queued_bytes.saturating_add(data.len()) > self.reply_budget {
            return Err(InputBudgetError::ReplyBudgetExceeded {
                queued: self.reply_queued_bytes,
                incoming: data.len(),
                max: self.reply_budget,
            });
        }
        self.reply_queued_bytes += data.len();
        self.reply_queue.push_back(PendingChunk {
            bytes: data,
            offset: 0,
            kind: Kind::Data,
            grant: None,
        });
        Ok(())
    }

    pub fn user_queued_bytes(&self) -> usize {
        self.user_queued_bytes
    }

    pub fn reply_queued_bytes(&self) -> usize {
        self.reply_queued_bytes
    }

    pub fn is_paste_active(&self) -> bool {
        self.paste_active
    }

    /// Write at most `max_bytes` to `sink`, preserving partial writes and prioritizing VT protocol
    /// replies whenever no user chunk is mid-partial-write.
    pub fn flush_step<W: Write>(&mut self, sink: &mut W, max_bytes: usize) -> io::Result<usize> {
        let mut written_total = 0usize;
        while written_total < max_bytes {
            let budget = max_bytes - written_total;
            // Prioritize VT replies unless a user chunk is already partially written.
            let user_mid_chunk = self.user_queue.front().is_some_and(|c| c.offset > 0);
            let use_reply = !user_mid_chunk && !self.reply_queue.is_empty();

            if use_reply {
                let Some(front) = self.reply_queue.front_mut() else {
                    break;
                };
                let slice = front.remaining();
                let to_send = &slice[..slice.len().min(budget)];
                let n = sink.write(to_send)?;
                if n == 0 {
                    break;
                }
                front.offset += n;
                self.reply_queued_bytes = self.reply_queued_bytes.saturating_sub(n);
                written_total += n;
                if front.remaining_len() == 0 {
                    self.reply_queue.pop_front();
                }
            } else if let Some(front) = self.user_queue.front_mut() {
                let slice = front.remaining();
                let to_send = &slice[..slice.len().min(budget)];
                let n = sink.write(to_send)?;
                if n == 0 {
                    break;
                }
                front.offset += n;
                self.user_queued_bytes = self.user_queued_bytes.saturating_sub(n);
                written_total += n;
                if front.remaining_len() == 0 {
                    let finished = self.user_queue.pop_front().unwrap();
                    if finished.kind == Kind::PasteStart {
                        self.paste_active = true;
                    } else if finished.kind == Kind::PasteEnd {
                        self.paste_active = false;
                    }
                }
            } else {
                break;
            }
        }
        Ok(written_total)
    }
}
