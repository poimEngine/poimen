//! Multi-origin resource projections (P16, #160, A13/A14/A26).
//!
//! Combines local `Reader` streams and remote `PeerReads` (`ListResources` + `Watch`) streams into
//! one unified view keyed by `(origin, uid)`. Each origin owns its own opaque cursor and snapshot
//! reconstruction: equal sequence numbers or UIDs on two origins never collide, an expired cursor
//! rebuilds that origin's slice without gaps afterwards, and a revoked origin is purged on the spot.
use poimen_domain::resource::Resource;
use poimen_protocol::v2::{Operation, Reply, Selector};
pub use poimen_sdk::watch::{Error, ResourceKey, Scope, Source, UnifiedProgress, UnifiedView};
use std::collections::BTreeMap;

/// Adapts any v2 `ListResources`/`Watch` RPC closure (for example `PeerReads::handle` or a network
/// client) into a [`Source`] usable by [`UnifiedProjection`] and [`UnifiedView`].
pub struct PeerSource<F> {
    call: F,
}

impl<F> PeerSource<F>
where
    F: FnMut(Operation) -> Reply,
{
    pub fn new(call: F) -> Self {
        Self { call }
    }
}

fn selector_from(scope: &Scope) -> Selector {
    Selector {
        workspace: scope.workspace.clone(),
        kind: scope.kind.clone(),
        target: scope.target.clone(),
        phase: scope.phase.clone(),
    }
}

fn map_reply_error(code: &str) -> Error {
    match code {
        "forbidden" => Error::Forbidden,
        "cursor_expired" => Error::CursorExpired,
        "frame_too_large" => Error::TooLarge,
        _ => Error::Storage,
    }
}

impl<F> Source for PeerSource<F>
where
    F: FnMut(Operation) -> Reply,
{
    fn list(
        &mut self,
        current: &Scope,
        continuation: Option<&str>,
    ) -> Result<poimen_sdk::watch::Page, Error> {
        let reply = (self.call)(Operation::ListResources {
            selector: selector_from(current),
            continuation: continuation.map(str::to_owned),
        });
        match reply {
            Reply::Resources { page } => Ok(page),
            Reply::Error { code, .. } => Err(map_reply_error(&code)),
            _ => Err(Error::InvalidDocument),
        }
    }

    fn watch(
        &mut self,
        current: &Scope,
        cursor: &str,
    ) -> Result<Option<poimen_sdk::watch::Frame>, Error> {
        let reply = (self.call)(Operation::Watch {
            selector: selector_from(current),
            cursor: cursor.to_owned(),
            watch_id: poimen_protocol::v2::Uuid::nil(),
            wait_ms: 0,
        });
        match reply {
            Reply::Watched { frame } => Ok(frame),
            Reply::Error { code, .. } => Err(map_reply_error(&code)),
            _ => Err(Error::InvalidDocument),
        }
    }
}

/// Summary of one bounded synchronization pass for an origin.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SyncReport {
    pub steps: usize,
    pub replaced: usize,
    pub relists: usize,
    pub changed: Vec<ResourceKey>,
    pub idle: bool,
}

/// Daemon-side unified projection over one or more origins (local and remote).
#[derive(Default)]
pub struct UnifiedProjection {
    view: UnifiedView,
}

impl UnifiedProjection {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn view(&self) -> &UnifiedView {
        &self.view
    }

    /// Pull one bounded step from `source` for `scope.origin`.
    pub fn pull_one(
        &mut self,
        source: &mut impl Source,
        scope: &Scope,
    ) -> Result<UnifiedProgress, Error> {
        self.view.pull(source, scope)
    }

    /// Advance `scope.origin` up to `max_steps` bounded pulls until idle or an error occurs.
    ///
    /// - Expired cursors trigger a snapshot relist and continue into Watch within the same budget.
    /// - `Error::Forbidden` immediately purges `scope.origin` and leaves other origins untouched.
    pub fn sync_origin(
        &mut self,
        source: &mut impl Source,
        scope: &Scope,
        max_steps: usize,
    ) -> Result<SyncReport, Error> {
        let mut report = SyncReport::default();
        for _ in 0..max_steps {
            match self.view.pull(source, scope)? {
                UnifiedProgress::Idle => {
                    report.idle = true;
                    break;
                }
                UnifiedProgress::Listing | UnifiedProgress::Bookmark => {
                    report.steps += 1;
                }
                UnifiedProgress::Relist => {
                    report.steps += 1;
                    report.relists += 1;
                }
                UnifiedProgress::Replaced => {
                    report.steps += 1;
                    report.replaced += 1;
                }
                UnifiedProgress::Changed(key) => {
                    report.steps += 1;
                    report.changed.push(key);
                }
            }
        }
        Ok(report)
    }

    /// Explicitly purge a revoked or removed origin from the unified projection.
    pub fn purge_origin(&mut self, origin: &str) -> bool {
        self.view.purge_origin(origin)
    }

    pub fn cursor(&self, origin: &str) -> Option<&str> {
        self.view.cursor(origin)
    }

    pub fn get(&self, origin: &str, uid: &str) -> Option<&Resource> {
        self.view.get(origin, uid)
    }

    pub fn snapshot(&self) -> BTreeMap<ResourceKey, Resource> {
        self.view.snapshot()
    }
}

#[cfg(test)]
mod tests;
