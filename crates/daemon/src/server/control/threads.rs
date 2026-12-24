//! Conversations. Only the operator can use them, also after their workspace
//! is gone: otherwise nobody could delete their text.
use super::*;
use crate::store::ThreadRecord;
use poimen_protocol::v2::threads::{ThreadEvents, ThreadInfo, ThreadPage, ThreadStorage};
use std::os::unix::ffi::{OsStrExt, OsStringExt};

const PAGE: usize = 50;

/// The user's limit, or the built-in one when their files cannot be read.
pub(in crate::server) fn threads_quota(uid: u32) -> u64 {
    let config = poimen_config::config_root(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
    .ok()
    .and_then(|root| poimen_config::load(&root, None, uid).ok())
    .map_or_else(Default::default, |loaded| loaded.config);
    u64::from(config.threads.quota_mib) << 20
}

fn info(record: ThreadRecord) -> ThreadInfo {
    ThreadInfo {
        thread: record.resource.uid,
        workspace: record.resource.workspace,
        title: record.title,
        cwd: git::GitPath::new(record.cwd.as_os_str().as_bytes()),
        created_at_ms: record.created_at_ms,
        phase: record.resource.status.phase,
        reason: record.resource.status.reason,
        last: record.seq,
        bytes: record.bytes,
    }
}

impl Session<'_> {
    fn threads(&self) -> Outcome<std::sync::MutexGuard<'_, crate::Store>> {
        if self.pane.is_some() || peer_pane(self.shared, self.lineage) != Ok(None) {
            return Err("forbidden");
        }
        Ok(lock(&self.shared.store))
    }

    pub(super) fn thread_create(
        &self,
        deadline: u64,
        workspace: &str,
        request: Uuid,
        title: &str,
        cwd: &git::GitPath,
    ) -> Outcome<Reply> {
        self.operator(workspace)?;
        let id = workspace.parse().map_err(|_| "invalid_request")?;
        let cwd = std::ffi::OsString::from_vec(cwd.bytes().ok_or("invalid_request")?);
        let mut store = self.threads()?;
        check(deadline)?;
        let thread = store
            .create_thread(&self.machine, id, request, title, cwd.as_ref())
            .map_err(|e| e.code())?;
        drop(store);
        self.shared.control.signal();
        Ok(Reply::Thread {
            thread: info(thread),
        })
    }

    pub(super) fn thread_get(&self, thread: Uuid) -> Outcome<Reply> {
        let thread = self.threads()?.thread(thread).map_err(|e| e.code())?;
        Ok(Reply::Thread {
            thread: info(thread),
        })
    }

    pub(super) fn thread_list(
        &self,
        workspace: Option<&str>,
        before: Option<Uuid>,
    ) -> Outcome<Reply> {
        let store = self.threads()?;
        let rows = store
            .threads(workspace, before, PAGE + 1)
            .map_err(|e| e.code())?;
        let used = store.threads_usage().map_err(|e| e.code())?;
        drop(store);
        let quota = self.shared.threads_quota;
        let mut page = ThreadPage {
            threads: vec![],
            next: None,
            storage: ThreadStorage {
                used,
                quota,
                nearly_full: used >= quota / 5 * 4,
            },
        };
        // Folders can be long, so a page may hold fewer than its maximum.
        let mut room = 60 * 1024usize;
        for row in rows {
            let row = info(row);
            let size = serde_json::to_vec(&row).map_err(|_| "internal")?.len() + 1;
            if page.threads.len() == PAGE || size > room {
                page.next = page.threads.last().map(|t| t.thread);
                break;
            }
            room -= size;
            page.threads.push(row);
        }
        Ok(Reply::Threads { page })
    }

    pub(super) fn thread_read(
        &self,
        conn: &UnixStream,
        deadline: u64,
        thread: Uuid,
        after: u64,
        wait_ms: u32,
    ) -> Outcome<Reply> {
        if wait_ms > v2::MAX_WAIT_MS {
            return Err("invalid_request");
        }
        let wait = (wait_ms as u64).min(deadline.saturating_sub(now()?));
        let until = Instant::now() + Duration::from_millis(wait);
        let key = (self.principal.clone(), String::new(), Uuid::now_v7());
        let mut last = after;
        let found = self.shared.control.wait(conn, key, until, || {
            check(deadline)?;
            let store = self.threads()?;
            let events = store.thread_events(thread, after).map_err(|e| e.code())?;
            last = store.thread(thread).map_err(|e| e.code())?.seq;
            Ok((!events.is_empty()).then_some(Reply::ThreadEvents {
                page: ThreadEvents {
                    thread,
                    last,
                    events,
                },
            }))
        })?;
        Ok(found.unwrap_or(Reply::ThreadEvents {
            page: ThreadEvents {
                thread,
                last,
                events: vec![],
            },
        }))
    }

    pub(super) fn thread_rename(&self, deadline: u64, thread: Uuid, title: &str) -> Outcome<Reply> {
        let mut store = self.threads()?;
        check(deadline)?;
        store
            .rename_thread(&self.machine, thread, title)
            .map_err(|e| e.code())?;
        drop(store);
        self.shared.control.signal();
        self.thread_get(thread)
    }

    pub(super) fn thread_delete(&self, deadline: u64, thread: Uuid) -> Outcome<Reply> {
        let mut store = self.threads()?;
        check(deadline)?;
        let deleted = store.delete_thread(&self.machine, thread);
        drop(store);
        self.shared.control.signal();
        deleted.map_err(|e| e.code())?;
        Ok(Reply::ThreadDeleted { thread })
    }
}
