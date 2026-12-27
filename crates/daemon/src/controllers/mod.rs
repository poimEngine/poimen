//! One pull-driven controller per authorized resource scope. The controller
//! owns scheduling. Domain workers run outside of its borrow and database reads.
pub mod autonomy;
pub mod claim;
pub mod issue_threads;
pub mod partitions;
pub mod patterns;
pub mod pr_feedback;
pub mod pull;
pub mod result;
pub use crate::queue::Outcome;
use crate::{
    ResourceError, Store,
    queue::{CAPACITY, Queue, Ticket, jitter},
};
use poimen_domain::resource::Resource;
use poimen_sdk::watch::{Change, Error, Next, Scope, Source};
use std::time::{Duration, Instant};
use uuid::Uuid;

#[derive(Debug, PartialEq, Eq)]
pub enum Poll {
    Progress,
    Idle,
    Backpressure,
    Relist,
}

#[derive(Debug)]
#[must_use = "finish the job before dropping it"]
pub struct Job {
    ticket: Ticket,
    resource: Option<Resource>,
}
impl Job {
    pub fn uid(&self) -> Uuid {
        self.ticket.uid
    }
    /// None means the object was deleted or left the authorized selector.
    pub fn resource(&self) -> Option<&Resource> {
        self.resource.as_ref()
    }
}

pub struct Controller {
    scope: Scope,
    queue: Queue,
    next: Option<Next>,
    rescan: bool,
    review: Instant,
    revoked: bool,
}

impl Controller {
    pub fn new(scope: Scope, now: Instant) -> Self {
        Self {
            scope,
            queue: Queue::default(),
            next: None,
            rescan: false,
            review: now,
            revoked: false,
        }
    }
    pub fn pending(&self) -> usize {
        self.queue.len()
    }
    pub fn next_review(&self) -> Instant {
        self.review
    }
    pub fn next_retry(&self) -> Option<Instant> {
        self.queue.next_retry()
    }

    /// Request another evaluation after a dependency or policy changes.
    pub fn signal(&mut self, uid: Uuid) -> bool {
        if self.revoked {
            return false;
        }
        let accepted = self.queue.signal(uid, true);
        if !accepted {
            self.rescan = true
        }
        accepted
    }

    pub fn revoke(&mut self) {
        self.revoked = true;
        self.next = None;
        self.queue = Queue::default();
    }

    fn authorize(&mut self, current: &Scope) -> Result<(), Error> {
        if self.revoked || current != &self.scope {
            self.revoke();
            Err(Error::Forbidden)
        } else {
            Ok(())
        }
    }

    /// One page or change at a time. Drain workers on Backpressure. On Idle
    /// wait for a write notification, the next timer or the reader heartbeat.
    pub fn poll(
        &mut self,
        source: &mut impl Source,
        current: &Scope,
        now: Instant,
    ) -> Result<Poll, Error> {
        self.authorize(current)?;
        if matches!(self.next, Some(Next::Watch(_))) && (self.rescan || now >= self.review) {
            self.next = None;
        }
        let result = match &self.next {
            Some(Next::Watch(cursor)) => source.watch(current, cursor).and_then(|frame| {
                let Some(frame) = frame else {
                    return Ok(Poll::Idle);
                };
                let uid = match frame.change {
                    Change::Added { resource } | Change::Modified { resource } => {
                        if !current.includes(&resource) {
                            return Err(Error::Forbidden);
                        }
                        Some(resource.uid)
                    }
                    Change::Deleted { uid, .. } => {
                        Some(Uuid::parse_str(&uid).map_err(|_| Error::InvalidDocument)?)
                    }
                    Change::Bookmark => None,
                    Change::Heartbeat => return Ok(Poll::Idle),
                };
                if let Some(uid) = uid
                    && !self.queue.signal(uid, true)
                {
                    // Hold this cursor until the changed key can be admitted.
                    return Ok(Poll::Backpressure);
                }
                self.next = Some(Next::Watch(frame.cursor));
                Ok(Poll::Progress)
            }),
            next => {
                // Reserve enough slots before consuming a single-use token.
                if CAPACITY - self.queue.len() < 100 {
                    return Ok(Poll::Backpressure);
                }
                let token = match next {
                    Some(Next::Continue(t)) => Some(t.as_str()),
                    _ => None,
                };
                let first = token.is_none();
                source.list(current, token).and_then(|page| {
                    if page.items.len() > 100 {
                        return Err(Error::TooLarge);
                    }
                    if first {
                        self.rescan = false
                    }
                    for resource in page.items {
                        if !current.includes(&resource) {
                            return Err(Error::Forbidden);
                        }
                        self.queue.signal(resource.uid, false);
                    }
                    if matches!(page.next, Next::Watch(_)) {
                        self.review = now + Duration::from_secs(60) + jitter(3000);
                    }
                    self.next = Some(page.next);
                    Ok(Poll::Progress)
                })
            }
        };
        match result {
            Err(Error::CursorExpired) => {
                self.next = None;
                Ok(Poll::Relist)
            }
            Err(Error::Forbidden) => {
                self.revoke();
                Err(Error::Forbidden)
            }
            other => other,
        }
    }

    /// Re-read the authoritative resource, never the wakeup payload. A stale
    /// observation must still pass the writer's conditional version check.
    pub fn begin(
        &mut self,
        store: &Store,
        current: &Scope,
        now: Instant,
    ) -> Result<Option<Job>, Error> {
        self.authorize(current)?;
        let Some(ticket) = self.queue.take(now) else {
            return Ok(None);
        };
        let resource = match store.resource(ticket.uid) {
            Ok(row) => current.includes(&row).then_some(row),
            Err(ResourceError::Missing) => None,
            Err(e) => {
                self.queue.finish(ticket, Outcome::Transient, now);
                return Err(match e {
                    ResourceError::Document(_) => Error::InvalidDocument,
                    _ => Error::Storage,
                });
            }
        };
        Ok(Some(Job { ticket, resource }))
    }

    pub fn finish(&mut self, job: Job, outcome: Outcome, now: Instant) -> bool {
        self.queue.finish(job.ticket, outcome, now)
    }
}
