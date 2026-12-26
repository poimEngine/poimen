//! Pull one bounded result at a time. Never publish an incomplete list.
use poimen_domain::resource::Resource;
pub use poimen_protocol::watch::{Change, Frame, Next, Page, Scope};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    CursorExpired,
    Forbidden,
    TooLarge,
    Storage,
    InvalidDocument,
}

pub trait Source {
    fn list(&mut self, current: &Scope, continuation: Option<&str>) -> Result<Page, Error>;
    fn watch(&mut self, current: &Scope, cursor: &str) -> Result<Option<Frame>, Error>;
}

#[derive(Debug, PartialEq, Eq)]
pub enum Progress {
    Listing,
    Replaced,
    Changed(String),
    Bookmark,
    Idle,
    Relist,
}

#[derive(Default)]
pub struct View {
    scope: Option<Scope>,
    rows: BTreeMap<String, Resource>,
    cursor: Option<String>,
    pending: BTreeMap<String, Resource>,
    continuation: Option<String>,
}

impl View {
    pub fn rows(&self) -> &BTreeMap<String, Resource> {
        &self.rows
    }

    pub fn cursor(&self) -> Option<&str> {
        self.cursor.as_deref()
    }

    pub fn revoke(&mut self) {
        *self = Self::default();
    }

    /// Keep the previous complete view until its replacement is available.
    pub fn relist(&mut self) {
        self.cursor = None;
        self.continuation = None;
        self.pending.clear();
    }

    pub fn pull(&mut self, source: &mut impl Source, current: &Scope) -> Result<Progress, Error> {
        if self.scope.as_ref() != Some(current) {
            self.revoke();
            self.scope = Some(current.clone());
        }
        match self.advance(source, current) {
            Err(Error::Forbidden) => {
                self.revoke();
                Err(Error::Forbidden)
            }
            Err(Error::CursorExpired) => {
                self.relist();
                Ok(Progress::Relist)
            }
            other => other,
        }
    }

    fn advance(&mut self, source: &mut impl Source, current: &Scope) -> Result<Progress, Error> {
        let Some(cursor) = &self.cursor else {
            let page = source.list(current, self.continuation.as_deref())?;
            for item in page.items {
                if !current.includes(&item) {
                    return Err(Error::Forbidden);
                }
                self.pending.insert(item.uid.to_string(), item);
            }
            return match page.next {
                Next::Continue(token) => {
                    self.continuation = Some(token);
                    Ok(Progress::Listing)
                }
                Next::Watch(token) => {
                    self.rows = std::mem::take(&mut self.pending);
                    self.continuation = None;
                    self.cursor = Some(token);
                    Ok(Progress::Replaced)
                }
            };
        };
        let Some(frame) = source.watch(current, cursor)? else {
            return Ok(Progress::Idle);
        };
        let progress = match frame.change {
            Change::Added { resource } | Change::Modified { resource } => {
                if !current.includes(&resource) {
                    return Err(Error::Forbidden);
                }
                let id = resource.uid.to_string();
                self.rows.insert(id.clone(), resource);
                Progress::Changed(id)
            }
            Change::Deleted { uid, .. } => {
                self.rows.remove(&uid);
                Progress::Changed(uid)
            }
            Change::Bookmark => Progress::Bookmark,
            Change::Heartbeat => return Ok(Progress::Idle),
        };
        self.cursor = Some(frame.cursor);
        Ok(progress)
    }
}

/// Composite key isolating resources by origin so identical sequences or UIDs from two origins
/// never collide in a unified projection (P16, #160, A13/A14).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ResourceKey {
    pub origin: String,
    pub uid: String,
}

impl ResourceKey {
    pub fn new(origin: impl Into<String>, uid: impl Into<String>) -> Self {
        Self {
            origin: origin.into(),
            uid: uid.into(),
        }
    }
}

/// Outcome of one bounded pull against an origin inside [`UnifiedView`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnifiedProgress {
    Listing,
    Replaced,
    Changed(ResourceKey),
    Bookmark,
    Idle,
    Relist,
}

/// Multi-origin projection uniting independent per-origin `List + Watch` views (P16, #160).
///
/// Each origin keeps its own [`Scope`], opaque cursor, and pending snapshot buffer:
/// - Equal sequence numbers or UIDs on two origins never collide (`ResourceKey { origin, uid }`).
/// - An expired cursor relists only that origin and replaces its slice atomically once complete.
/// - A revoked origin (`Error::Forbidden` or [`Self::purge_origin`]) purges only that origin's
///   rows and cursor while leaving every other origin intact.
#[derive(Default)]
pub struct UnifiedView {
    origins: BTreeMap<String, View>,
}

impl UnifiedView {
    /// Pull one bounded step for `current.origin`. On `Error::Forbidden`, that origin's view and
    /// cursor are purged immediately before returning the error.
    pub fn pull(
        &mut self,
        source: &mut impl Source,
        current: &Scope,
    ) -> Result<UnifiedProgress, Error> {
        let origin = current.origin.clone();
        let view = self.origins.entry(origin.clone()).or_default();
        match view.pull(source, current) {
            Ok(Progress::Listing) => Ok(UnifiedProgress::Listing),
            Ok(Progress::Replaced) => Ok(UnifiedProgress::Replaced),
            Ok(Progress::Changed(uid)) => {
                Ok(UnifiedProgress::Changed(ResourceKey::new(origin, uid)))
            }
            Ok(Progress::Bookmark) => Ok(UnifiedProgress::Bookmark),
            Ok(Progress::Idle) => Ok(UnifiedProgress::Idle),
            Ok(Progress::Relist) => Ok(UnifiedProgress::Relist),
            Err(Error::Forbidden) => {
                self.origins.remove(&origin);
                Err(Error::Forbidden)
            }
            Err(other) => Err(other),
        }
    }

    /// Remove all cached rows and the cursor for `origin`. Returns `true` if it was present.
    pub fn purge_origin(&mut self, origin: &str) -> bool {
        self.origins.remove(origin).is_some()
    }

    /// Current opaque Watch cursor for `origin`, if its snapshot is ready.
    pub fn cursor(&self, origin: &str) -> Option<&str> {
        self.origins.get(origin).and_then(View::cursor)
    }

    /// Look up one resource by `(origin, uid)` without cross-origin collisions.
    pub fn get(&self, origin: &str, uid: &str) -> Option<&Resource> {
        self.origins.get(origin).and_then(|v| v.rows().get(uid))
    }

    /// Rows currently projected for one origin.
    pub fn origin_rows(&self, origin: &str) -> Option<&BTreeMap<String, Resource>> {
        self.origins.get(origin).map(View::rows)
    }

    /// Active origins tracked by this unified view.
    pub fn origins(&self) -> impl Iterator<Item = &str> {
        self.origins.keys().map(String::as_str)
    }

    /// Total number of projected resources across all origins.
    pub fn len(&self) -> usize {
        self.origins.values().map(|v| v.rows().len()).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Unified, deterministically ordered snapshot across all active origins.
    pub fn snapshot(&self) -> BTreeMap<ResourceKey, Resource> {
        let mut out = BTreeMap::new();
        for (origin, view) in &self.origins {
            for (uid, resource) in view.rows() {
                out.insert(
                    ResourceKey::new(origin.clone(), uid.clone()),
                    resource.clone(),
                );
            }
        }
        out
    }
}
