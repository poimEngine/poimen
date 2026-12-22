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
