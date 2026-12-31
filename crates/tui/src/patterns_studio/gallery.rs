//! Cache immutable metadata pages for the current workspace across overlay closes.
//! File discovery is separate from revision invalidation: an editor can modify a
//! working copy before the daemon has observed its revision.
use super::*;
use poimen_sdk::library::GalleryEntry;
use std::{cell::RefCell, collections::VecDeque, rc::Rc};

pub(super) const WINDOW_ROWS: u32 = 48;

#[derive(Clone)]
pub struct GalleryRow {
    pub name: String,
    pub tier: PatternTier,
    pub(super) event_driven: bool,
    pub(super) resolved: Option<ResolvedPattern>,
}
impl From<ResolvedPattern> for GalleryRow {
    fn from(p: ResolvedPattern) -> Self {
        Self {
            name: p.name.clone(),
            tier: p.tier,
            event_driven: p.flow.is_event_driven(),
            resolved: Some(p),
        }
    }
}

#[derive(Clone)]
pub(super) struct Page {
    pub rows: Vec<GalleryEntry>,
    pub total: u32,
    pub position: Option<u32>,
    pub snapshot: u64,
}
type PageKey = (PatternTier, String, u32, Option<String>);
#[derive(Default)]
pub(super) struct Cache {
    pages: VecDeque<(PageKey, Page)>,
    // Only pristine drafts enter this cache. Each selection gets independent edit history.
    previews: VecDeque<(PatternTier, poimen_sdk::control::Uuid, draft::Draft)>,
    pub watches: BTreeMap<PatternTier, Watch>,
}

impl Cache {
    pub fn preview(
        &self,
        tier: PatternTier,
        revision: poimen_sdk::control::Uuid,
    ) -> Option<draft::Draft> {
        self.previews
            .iter()
            .find(|(t, r, _)| (*t, *r) == (tier, revision))
            .map(|(_, _, d)| d.clone())
    }
    pub fn remember_preview(
        &mut self,
        tier: PatternTier,
        revision: poimen_sdk::control::Uuid,
        draft: &draft::Draft,
    ) {
        if self.previews.len() == 2 {
            self.previews.pop_front();
        }
        self.previews.push_back((tier, revision, draft.clone()));
    }
    pub fn page(
        &self,
        tier: PatternTier,
        query: &str,
        offset: u32,
        anchor: Option<&str>,
    ) -> Option<Page> {
        self.pages
            .iter()
            .find(|((t, q, o, a), _)| {
                *t == tier && q == query && *o == offset && a.as_deref() == anchor
            })
            .map(|(_, p)| p.clone())
    }
    pub fn invalidate(&mut self, tier: PatternTier) {
        self.pages.retain(|((t, ..), _)| *t != tier);
    }
    pub fn insert(
        &mut self,
        tier: PatternTier,
        query: &str,
        offset: u32,
        anchor: Option<&str>,
        page: Page,
    ) {
        if self.pages.len() == 16 {
            self.pages.pop_front();
        }
        self.pages.push_back((
            (tier, query.into(), offset, anchor.map(str::to_owned)),
            page,
        ));
    }
}

#[derive(PartialEq)]
struct WorkspaceKey {
    socket: PathBuf,
    socket_identity: Option<(u64, u64)>,
    workspace: String,
    config_root: PathBuf,
    cwd: PathBuf,
}
type WorkspaceCache = Rc<RefCell<Cache>>;
thread_local! {
    static ACTIVE:RefCell<Option<(WorkspaceKey, WorkspaceCache)>> = const {RefCell::new(None)};
}
pub(super) fn workspace_cache(
    socket: &Path,
    ws: &str,
    root: &Path,
    cwd: &Path,
) -> Rc<RefCell<Cache>> {
    use std::os::unix::fs::MetadataExt;
    let key = WorkspaceKey {
        socket: socket.into(),
        socket_identity: std::fs::metadata(socket).ok().map(|m| (m.dev(), m.ino())),
        workspace: ws.into(),
        config_root: root.into(),
        cwd: cwd.into(),
    };
    ACTIVE.with_borrow_mut(|slot| {
        if slot.as_ref().is_none_or(|(old, _)| *old != key) {
            *slot = Some((key, Default::default()));
        }
        slot.as_ref().unwrap().1.clone()
    })
}

pub(super) enum Changes {
    Full,
    Names(std::collections::BTreeSet<String>),
}
#[derive(Default)]
pub(super) struct Watch {
    #[cfg(target_os = "linux")]
    watch: Option<(std::os::fd::OwnedFd, u64, u64)>,
    #[cfg(target_os = "linux")]
    missing: bool,
}
impl Watch {
    pub fn drain(&mut self, dir: &Path) -> Changes {
        #[cfg(not(target_os = "linux"))]
        {
            let _ = dir;
            Changes::Full
        }
        #[cfg(target_os = "linux")]
        {
            use rustix::fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags};
            use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
            let mut names = std::collections::BTreeSet::new();
            let meta = match std::fs::symlink_metadata(dir) {
                Ok(m) if m.is_dir() => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    self.watch = None;
                    return if std::mem::replace(&mut self.missing, true) {
                        Changes::Names(names)
                    } else {
                        Changes::Full
                    };
                }
                _ => {
                    *self = Self::default();
                    return Changes::Full;
                }
            };
            self.missing = false;
            if let Some((fd, dev, ino)) = &self.watch
                && (*dev, *ino) == (meta.dev(), meta.ino())
            {
                let mut buf = [std::mem::MaybeUninit::uninit(); 4096];
                let mut reader = inotify::Reader::new(fd, &mut buf);
                loop {
                    match reader.next() {
                        Err(rustix::io::Errno::AGAIN) => return Changes::Names(names),
                        Err(_) => break,
                        Ok(event) => {
                            if event.events().intersects(
                                ReadFlags::QUEUE_OVERFLOW
                                    | ReadFlags::IGNORED
                                    | ReadFlags::MOVE_SELF
                                    | ReadFlags::DELETE_SELF,
                            ) {
                                break;
                            }
                            let Some(name) = event.file_name() else { break };
                            let path = Path::new(std::ffi::OsStr::from_bytes(name.to_bytes()));
                            if matches!(
                                path.extension().and_then(|s| s.to_str()),
                                Some("json" | "toml")
                            ) {
                                let Some(slug) = path.file_stem().and_then(|s| s.to_str()) else {
                                    break;
                                };
                                names.insert(slug.to_owned());
                                if names.len() > 64 {
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            // Install the watch before reconciliation so concurrent writes stay queued.
            let flags = WatchFlags::CLOSE_WRITE
                | WatchFlags::MODIFY
                | WatchFlags::ATTRIB
                | WatchFlags::CREATE
                | WatchFlags::DELETE
                | WatchFlags::MOVED_FROM
                | WatchFlags::MOVED_TO
                | WatchFlags::DELETE_SELF
                | WatchFlags::MOVE_SELF;
            self.watch = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)
                .ok()
                .and_then(|fd| {
                    inotify::add_watch(&fd, dir, flags).ok()?;
                    Some((fd, meta.dev(), meta.ino()))
                });
            Changes::Full
        }
    }
}
