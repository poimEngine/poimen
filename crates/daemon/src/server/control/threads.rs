//! Conversations. Only the operator can use them, also after their workspace
//! is gone: otherwise nobody could delete their text.
use super::*;
use crate::ThreadError;
use crate::server::conversation;
use crate::store::ThreadRecord;
use poimen_config::PermissionCeiling;
use poimen_protocol::v2::threads::{
    self as threads, PermissionMode, RequestAnswer, ThreadAccess, ThreadEvents, ThreadInfo,
    ThreadPage, ThreadStorage,
};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::Path;

fn attachment_error(error: std::io::Error) -> &'static str {
    match error.to_string().as_str() {
        "attachment quota exceeded" => "quota_exceeded",
        "attachment conflict" => "conflict",
        "attachment checksum mismatch" => "checksum_mismatch",
        "invalid attachment" | "invalid attachment block" | "attachment unavailable" => {
            "invalid_request"
        }
        _ => "internal",
    }
}

const PAGE: usize = 50;

pub(in crate::server) fn user_config(uid: u32) -> Option<poimen_config::Config> {
    load_config(uid, None)
}

fn load_config(uid: u32, folder: Option<&Path>) -> Option<poimen_config::Config> {
    let project = folder.map(|f| f.join(".poimen/config.toml"));
    poimen_config::config_root(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
    .ok()
    .and_then(|root| poimen_config::load(&root, project.as_deref(), uid).ok())
    .map(|loaded| loaded.config)
}

/// The user's limit, or the built-in one when their files cannot be read.
pub(in crate::server) fn threads_quota(uid: u32) -> u64 {
    let config = user_config(uid).unwrap_or_default();
    u64::from(config.threads.quota_mib) << 20
}

/// What limits a conversation.
pub(in crate::server) struct Limits {
    pub config: poimen_config::Config,
    pub ceiling: PermissionCeiling,
    by: &'static str,
}

/// Vendors and the limit of the machine come only from the user's own files.
/// The project in the folder of the conversation can tighten its role.
pub(in crate::server) fn limits(uid: u32, role: Option<&str>, folder: &Path) -> Outcome<Limits> {
    let config = load_config(uid, role.map(|_| folder)).ok_or("invalid_config")?;
    let mut ceiling = config.threads.permission_ceiling;
    let mut by = "machine";
    if let Some(role) = role {
        let role = config.roles.get(role).ok_or("unknown_role")?.ceiling();
        if role < ceiling {
            (ceiling, by) = (role, "role");
        }
    }
    if ceiling == PermissionCeiling::Full {
        by = "none";
    }
    Ok(Limits {
        config,
        ceiling,
        by,
    })
}

pub(in crate::server) fn thread_limits(uid: u32, record: &ThreadRecord) -> Outcome<Limits> {
    let mut limits = limits(uid, record.role.as_deref(), &record.cwd)?;
    if let Some(pin) = record.flow_ceiling.map(level)
        && pin <= limits.ceiling
    {
        limits.ceiling = pin;
        limits.by = "flow";
    }
    Ok(limits)
}

pub(in crate::server) fn level(mode: PermissionMode) -> PermissionCeiling {
    match mode {
        PermissionMode::Deny => PermissionCeiling::Deny,
        PermissionMode::Ask => PermissionCeiling::Ask,
        PermissionMode::Edit => PermissionCeiling::Edit,
        PermissionMode::Full => PermissionCeiling::Full,
    }
}

/// Without the lock of the store.
/// Sent after a usage limit unless the operator writes another message.
const AFTER_LIMIT: &str = "The usage limit has ended. Go on with the task where you stopped.";

fn info(shared: &Shared, record: ThreadRecord) -> ThreadInfo {
    let live = conversation::steering(shared, record.resource.uid);
    ThreadInfo {
        steering: live.unwrap_or_default(),
        thread: record.resource.uid,
        workspace: record.resource.workspace,
        title: record.title,
        cwd: git::GitPath::new(record.cwd.as_os_str().as_bytes()),
        created_at_ms: record.created_at_ms,
        phase: record.resource.status.phase,
        reason: record.resource.status.reason,
        last: record.seq,
        bytes: record.bytes,
        vendor: record.vendor,
        queued: record.queued,
        paused: record.paused,
        agent: record.agent || live.is_some(),
        requests: record.requests,
        role: record.role,
        mode: record.mode,
        forked_from: record.origin.map(|o| threads::ThreadFork {
            thread: o.thread,
            turn: o.turn,
        }),
        limit: record.limit,
        account: record
            .account
            .map(|(provider, id)| account_ref(provider, id)),
    }
}

/// An account by reference, with its alias while it stays linked.
fn account_ref(provider: String, id: String) -> threads::ThreadAccount {
    let found = conversation::accounts()
        .ok()
        .and_then(|all| all.into_iter().find(|a| a.id == id && a.active()));
    let provider = found
        .as_ref()
        .map(|a| a.provider.clone())
        .unwrap_or_else(|| poimen_config::accounts::chat_provider(&provider).to_owned());
    let alias = found.map(|a| a.alias);
    threads::ThreadAccount {
        id,
        provider,
        alias,
    }
}

impl Session<'_> {
    pub(super) fn thread_operator(&self) -> Outcome<()> {
        if self.pane.is_some() || !self.client && peer_pane(self.shared, self.lineage) != Ok(None) {
            return Err("forbidden");
        }
        Ok(())
    }

    fn threads(&self) -> Outcome<std::sync::MutexGuard<'_, crate::Store>> {
        self.thread_operator()?;
        Ok(lock(&self.shared.store))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn thread_create(
        &self,
        deadline: u64,
        workspace: &str,
        request: Uuid,
        title: &str,
        cwd: &git::GitPath,
        role: Option<&str>,
        mode: Option<PermissionMode>,
        account: Option<&str>,
    ) -> Outcome<Reply> {
        self.operator(workspace)?;
        let id = workspace.parse().map_err(|_| "invalid_request")?;
        let cwd = std::ffi::OsString::from_vec(cwd.bytes().ok_or("invalid_request")?);
        self.thread_operator()?;
        // A repeated request does not depend on what the configuration says now.
        let new = lock(&self.shared.store).thread(request).is_err();
        if new && (role.is_some() || mode.is_some()) {
            let limits = limits(self.shared.cfg.owner_uid, role, cwd.as_ref())?;
            if mode.is_some_and(|m| level(m) > limits.ceiling) {
                return Err("mode_above_ceiling");
            }
        }
        // Chosen explicitly: only the user file says which accounts exist.
        let account = match account {
            Some(sel) => {
                let all = conversation::accounts()?;
                let a = all
                    .iter()
                    .find(|a| a.active() && a.alias == sel)
                    .or_else(|| all.iter().find(|a| a.id == sel))
                    .ok_or("account_not_found")?;
                if !a.active() {
                    return Err("account_unavailable");
                }
                Some((a.provider.clone(), a.id.clone()))
            }
            None => None,
        };
        let mut store = self.threads()?;
        check(deadline)?;
        let thread = store
            .create_thread_with_account(
                &self.machine,
                id,
                request,
                title,
                cwd.as_ref(),
                role,
                mode,
                account.as_ref().map(|(p, a)| (p.as_str(), a.as_str())),
            )
            .map_err(|e| e.code())?;
        drop(store);
        self.shared.control.signal();
        Ok(Reply::Thread {
            thread: info(self.shared, thread),
        })
    }

    pub(super) fn thread_fork(
        &self,
        deadline: u64,
        source: Uuid,
        request: Uuid,
        turn: Option<Uuid>,
        title: &str,
        worktree: bool,
    ) -> Outcome<Reply> {
        let from = self.threads()?.thread(source).map_err(|e| e.code())?;
        self.operator(&from.resource.workspace)?;
        self.thread_operator()?;
        let repeated = self.threads()?.thread(request).is_ok();
        let mut cwd = from.cwd.clone();
        if worktree && !repeated {
            let name = format!("fork-{}", &request.simple().to_string()[..8]);
            cwd = match crate::adapters::maybe_create_git_worktree(&from.cwd, &name) {
                Ok(Some((path, _branch))) => path,
                Ok(None) => return Err("not_a_repository"),
                Err(_) => return Err("worktree_failed"),
            };
        }
        let title = match title {
            "" => format!("{} (fork)", from.title).trim().to_string(),
            title => title.to_string(),
        };
        check(deadline)?;
        let thread = self
            .threads()?
            .fork_thread(&self.machine, source, request, turn, &title, &cwd)
            .map_err(|e| e.code())?;
        self.shared.control.signal();
        Ok(Reply::Thread {
            thread: info(self.shared, thread),
        })
    }

    pub(super) fn thread_get(&self, thread: Uuid) -> Outcome<Reply> {
        let thread = self.threads()?.thread(thread).map_err(|e| e.code())?;
        Ok(Reply::Thread {
            thread: info(self.shared, thread),
        })
    }

    pub(super) fn thread_checkpoints(&self, thread: Uuid) -> Outcome<Reply> {
        let mut all = self
            .threads()?
            .thread_checkpoints(thread)
            .map_err(|e| e.code())?;
        // ponytail: the last 100 fit one frame; page with `after` if someone needs older ones.
        let omitted = all.len().saturating_sub(100);
        all.drain(..omitted);
        Ok(Reply::ThreadCheckpoints {
            checkpoints: threads::ThreadCheckpoints {
                thread,
                backups: self
                    .threads()?
                    .backups(thread)
                    .map_err(|e| e.code())?
                    .into_iter()
                    .take(100)
                    .collect(),
                checkpoints: all,
                omitted: omitted as u64,
            },
        })
    }

    /// Only for the user: it reads the files of the folder.
    pub(super) fn thread_diff(&self, deadline: u64, thread: Uuid, turn: Uuid) -> Outcome<Reply> {
        self.thread_operator()?;
        let record = self.threads()?.thread(thread).map_err(|e| e.code())?;
        let all = self
            .threads()?
            .thread_checkpoints(thread)
            .map_err(|e| e.code())?;
        let saved = |edge: &str| {
            all.iter()
                .find(|p| p.turn == turn && p.edge == edge && p.state == "saved")
                .and_then(|p| p.refname.clone())
        };
        let (Some(from), Some(to)) = (saved("start"), saved("end")) else {
            return Err("checkpoint_missing");
        };
        check(deadline)?;
        let names = [from.clone(), to.clone()];
        lock(&self.shared.checkpoints_in_use).extend(names.iter().cloned());
        let result = crate::git::checkpoints::diff(&record.cwd, &from, &to);
        let mut in_use = lock(&self.shared.checkpoints_in_use);
        names.iter().for_each(|n| {
            in_use.remove(n);
        });
        drop(in_use);
        let (stat, patch, cut) = result.map_err(|_| "git_failed")?;
        Ok(Reply::ThreadDiff {
            diff: threads::TurnDiff {
                thread,
                turn,
                stat,
                patch,
                cut,
            },
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn thread_restore(
        &self,
        conn: &UnixStream,
        deadline: u64,
        thread: Uuid,
        source: Uuid,
        edge: threads::RestoreEdge,
        path: Option<&str>,
        confirm: Option<&str>,
    ) -> Outcome<Reply> {
        use crate::git::checkpoints::{
            self,
            restore::{Source, backup_ref},
        };
        use threads::{RestoreEdge, RestorePlan};
        let cwd = self.threads()?.thread(thread).map_err(|e| e.code())?.cwd;
        let (root, _) = checkpoints::repository(&cwd)
            .map_err(|_| "git_failed")?
            .ok_or("checkpoint_missing")?;
        // Reserve while holding the same gate as send/next. Git runs without
        // the conversation or database mutex, including in an unrelated repo.
        let target = {
            let _live = lock(&self.shared.conversations);
            let store = self.threads()?;
            if store.thread(thread).map_err(|e| e.code())?.cwd != cwd {
                return Err("conflict");
            }
            for (id, _) in store.unfinished_threads().map_err(|e| e.code())? {
                if store.active_turn(id).map_err(|e| e.code())?.is_some() {
                    let other = store.thread(id).map_err(|e| e.code())?.cwd;
                    if id == thread || other.canonicalize().is_ok_and(|p| p.starts_with(&root)) {
                        return Err("turn_active");
                    }
                }
            }
            let target = if edge == RestoreEdge::Undo {
                let (commit, paths) = store.backup(thread, source).map_err(|e| e.code())?;
                Source {
                    name: backup_ref(thread, source),
                    commit,
                    undo: Some(paths),
                }
            } else {
                let side = if edge == RestoreEdge::Start {
                    "start"
                } else {
                    "end"
                };
                let point = store
                    .thread_checkpoints(thread)
                    .map_err(|e| e.code())?
                    .into_iter()
                    .find(|p| p.turn == source && p.edge == side && p.state == "saved")
                    .ok_or("checkpoint_missing")?;
                Source {
                    name: format!("{}/{thread}/{source}-{side}", checkpoints::ROOT),
                    commit: point.commit.ok_or("checkpoint_missing")?,
                    undo: None,
                }
            };
            check(deadline)?;
            if !lock(&self.shared.restoring).insert(root.clone()) {
                return Err("busy");
            }
            target
        };
        let plan = RestorePlan {
            thread,
            source,
            edge,
            write: vec![],
            remove: vec![],
            staged: vec![],
            skipped: vec![],
            warning: concat!(
                "Files only. The conversation stays at its current turn. ",
                "Use thread fork to branch from an earlier turn."
            )
            .into(),
            confirm: String::new(),
            backup: None,
        };
        let result = self.git_call(conn, deadline).and_then(|call| {
            call.restore(
                &self.shared.git,
                &root,
                target,
                path,
                confirm,
                plan,
                conversation::MAX_OBJECTS,
                |id, commit, scope| {
                    check(deadline)?;
                    self.threads()?
                        .save_backup(thread, id, commit, scope)
                        .map_err(|e| e.code())
                },
            )
        });
        lock(&self.shared.restoring).remove(&root);
        Ok(Reply::ThreadRestore { restore: result? })
    }

    pub(super) fn thread_usage(&self, thread: Uuid) -> Outcome<Reply> {
        let usage = self.threads()?.thread_usage(thread).map_err(|e| e.code())?;
        Ok(Reply::ThreadUsage { usage })
    }

    pub(super) fn thread_handoff(
        &self,
        deadline: u64,
        thread: Uuid,
        vendor: &str,
        submit: Option<threads::HandoffSubmit>,
    ) -> Outcome<Reply> {
        self.thread_operator()?;
        check(deadline)?;
        conversation::handoff(self.shared, thread, vendor, submit, deadline)
    }

    pub(super) fn thread_access(&self, thread: Uuid, vendor: Option<&str>) -> Outcome<Reply> {
        let record = self.threads()?.thread(thread).map_err(|e| e.code())?;
        let name = record.vendor.as_deref().or(vendor);
        let limits = thread_limits(self.shared.cfg.owner_uid, &record)?;
        let vendor = name.map(|name| {
            let vendor = limits.config.vendors.get(name).filter(|v| !v.disabled);
            vendor.ok_or("unknown_vendor")
        });
        let next = vendor.map(|vendor| {
            let vendor = vendor?;
            let (level, native) = vendor.mode(record.mode.map(level), limits.ceiling)?;
            conversation::installed(&record, vendor)?;
            Ok((level, native.to_owned()))
        });
        let (next, mut problem) = match next.transpose() {
            Ok(next) => (next, None),
            Err(code) => (None, Some(code)),
        };
        // Shown before the first message, so nobody sends with a surprise account.
        let account = match name.map(|n| conversation::thread_account(&record, n)) {
            Some(Ok(a)) => a.map(|a| account_ref(a.provider, a.id)),
            Some(Err(code)) => {
                problem = problem.or(Some(code));
                None
            }
            None => None,
        };
        let modes = vendor.and_then(Outcome::ok).map(|v| &v.acp_modes);
        let named = |wanted| {
            PermissionMode::ALL
                .into_iter()
                .find(|m| level(*m) == wanted)
        };
        Ok(Reply::ThreadAccess {
            access: Box::new(ThreadAccess {
                thread,
                vendor: name.map(str::to_owned),
                role: record.role.clone(),
                chosen: record.mode,
                ceiling: named(limits.ceiling).ok_or("internal")?,
                limited_by: limits.by.into(),
                available: PermissionMode::ALL
                    .into_iter()
                    .filter(|m| level(*m) <= limits.ceiling)
                    .filter(|m| modes.is_some_and(|modes| modes.contains_key(&level(*m))))
                    .collect(),
                mode: next.as_ref().and_then(|(level, _)| named((*level)?)),
                native: next.map(|(_, native)| native),
                problem: problem.map(str::to_owned),
                current: conversation::mode(self.shared, thread),
                account,
                applies: "next_turn".into(),
            }),
        })
    }

    pub(super) fn thread_set_mode(
        &self,
        deadline: u64,
        thread: Uuid,
        mode: PermissionMode,
    ) -> Outcome<Reply> {
        // Keep the profile we validate until its new mode has been recorded.
        let live = lock(&self.shared.conversations);
        let record = self.threads()?.thread(thread).map_err(|e| e.code())?;
        let limits = thread_limits(self.shared.cfg.owner_uid, &record)?;
        if level(mode) > limits.ceiling {
            return Err("mode_above_ceiling");
        }
        if let Some(vendor) = &record.vendor {
            let vendor = limits.config.vendors.get(vendor).ok_or("unknown_vendor")?;
            vendor.mode(Some(level(mode)), limits.ceiling)?;
        }
        check(deadline)?;
        self.threads()?
            .set_thread_mode(&self.machine, thread, mode)
            .map_err(|e| e.code())?;
        self.shared.control.signal();
        drop(live);
        self.thread_access(thread, None)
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
            let row = info(self.shared, row);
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
        // Its checkpoints go with it (ADR-0022 §4).
        let cwd = store.thread(thread).map(|t| t.cwd).ok();
        if cwd
            .as_ref()
            .is_some_and(|p| conversation::restoring(self.shared, p))
        {
            return Err("busy");
        }
        let mut refs: Vec<String> = store
            .thread_checkpoints(thread)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|p| p.refname)
            .collect();
        refs.extend(
            store
                .backups(thread)
                .map_err(|e| e.code())?
                .into_iter()
                .map(|id| crate::git::checkpoints::restore::backup_ref(thread, id)),
        );
        let deleted = store.delete_thread(&self.machine, thread);
        drop(store);
        if deleted.is_ok()
            && let Some(cwd) = cwd
        {
            let _ = crate::git::checkpoints::delete(&cwd, &refs);
        }
        self.shared.control.signal();
        deleted.map_err(|e| e.code())?;
        Ok(Reply::ThreadDeleted { thread })
    }

    fn attachment_actor(&self) -> Outcome<poimen_domain::access::ActorId> {
        self.thread_operator()?;
        poimen_domain::access::ActorId::parse(&self.principal).map_err(|_| "forbidden")
    }

    pub(super) fn attachment_begin(&self, upload: crate::AttachmentUpload) -> Outcome<Reply> {
        let actor = self.attachment_actor()?;
        let limits = crate::AttachmentLimits {
            file: threads::MAX_ATTACHMENT_BYTES as u64,
            message: 704 * 1024,
            user: 64 * 1024 * 1024,
        };
        let confirmed = lock(&self.shared.store)
            .begin_attachment(&actor, &upload, &limits)
            .map_err(attachment_error)?;
        Ok(Reply::AttachmentOffset {
            uid: upload.uid,
            confirmed,
        })
    }

    pub(super) fn attachment_append(&self, uid: Uuid, offset: u64, data: &str) -> Outcome<Reply> {
        let actor = self.attachment_actor()?;
        let block = v2::artifacts::ArtifactChunk::decode(data).ok_or("invalid_request")?;
        let confirmed = lock(&self.shared.store)
            .append_attachment(&actor, uid, offset, &block)
            .map_err(attachment_error)?;
        Ok(Reply::AttachmentOffset { uid, confirmed })
    }

    pub(super) fn thread_send(
        &self,
        deadline: u64,
        thread: Uuid,
        request: Uuid,
        vendor: Option<&str>,
        text: &str,
        attachments: Option<&[Uuid]>,
    ) -> Outcome<Reply> {
        let actor = self.attachment_actor()?;
        if attachments.is_some_and(|ids| ids.is_empty() || ids.len() > threads::MAX_ATTACHMENTS) {
            return Err("invalid_request");
        }
        check(deadline)?;
        // What the user sends replaces what was to go on by itself (P69).
        let _ = self.threads()?.cancel_continuation(thread);
        let message = conversation::send(
            self.shared,
            thread,
            request,
            text,
            vendor,
            attachments.map(|ids| (&actor, ids)),
            None,
        )?;
        Ok(Reply::ThreadMessage { message })
    }

    /// Allow one continuation after the usage limit of the thread ends (P69).
    pub(super) fn thread_continue(&self, thread: Uuid, text: Option<&str>) -> Outcome<Reply> {
        self.thread_operator()?;
        let text = text.unwrap_or(AFTER_LIMIT);
        conversation::check_text(text)?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as i64);
        let scheduled = self.threads()?.schedule_after_limit(thread, text, now);
        scheduled.map_err(|e| match e {
            ThreadError::Invalid => "reset_unknown",
            e => e.code(),
        })?;
        self.shared.control.signal();
        self.thread_get(thread)
    }

    pub(super) fn thread_interrupt(
        &self,
        deadline: u64,
        thread: Uuid,
        turn: Uuid,
    ) -> Outcome<Reply> {
        self.thread_operator()?;
        check(deadline)?;
        let _ = self.threads()?.cancel_continuation(thread);
        let message = conversation::interrupt(self.shared, thread, turn)?;
        Ok(Reply::ThreadMessage { message })
    }

    pub(super) fn thread_steer(
        &self,
        deadline: u64,
        thread: Uuid,
        turn: Uuid,
        request: Uuid,
        text: &str,
    ) -> Outcome<Reply> {
        self.thread_operator()?;
        check(deadline)?;
        let message = conversation::steer(self.shared, thread, turn, request, text)?;
        Ok(Reply::ThreadMessage { message })
    }

    pub(super) fn thread_requests(
        &self,
        conn: &UnixStream,
        deadline: u64,
        thread: Option<Uuid>,
        resolved: bool,
        after: u64,
        wait_ms: u32,
    ) -> Outcome<Reply> {
        if wait_ms > v2::MAX_WAIT_MS || after > i64::MAX as u64 {
            return Err("invalid_request");
        }
        let wait = (wait_ms as u64).min(deadline.saturating_sub(now()?));
        let until = Instant::now() + Duration::from_millis(wait);
        let key = (self.principal.clone(), String::new(), Uuid::now_v7());
        let mut page = Default::default();
        self.shared.control.wait(conn, key, until, || {
            check(deadline)?;
            let found = self.threads()?.thread_requests(thread, resolved, after);
            page = found.map_err(|e| e.code())?;
            let new = !page.requests.is_empty();
            Ok(new.then_some(Reply::ThreadRequests { page: page.clone() }))
        })?;
        Ok(Reply::ThreadRequests { page })
    }

    /// An agent cannot call this, neither for its own requests nor for others.
    pub(super) fn thread_answer(
        &self,
        deadline: u64,
        thread: Uuid,
        request: Uuid,
        request_id: Uuid,
        answer: &RequestAnswer,
    ) -> Outcome<Reply> {
        self.thread_operator()?;
        check(deadline)?;
        let by = &self.principal;
        match conversation::answer(self.shared, thread, request, request_id, answer, by) {
            Ok(request) => Ok(Reply::ThreadRequest {
                request: request.into(),
            }),
            Err(ThreadError::Answered(first)) => Ok(Reply::Error {
                code: "conflict".into(),
                message: "someone answered this request before".into(),
                decision: Some(first),
            }),
            Err(e) => Err(e.code()),
        }
    }

    pub(super) fn thread_close(&self, deadline: u64, thread: Uuid) -> Outcome<Reply> {
        self.thread_operator()?;
        check(deadline)?;
        let _ = self.threads()?.cancel_continuation(thread);
        conversation::stop_agent(self.shared, thread)?;
        self.thread_get(thread)
    }

    pub(super) fn thread_message_edit(
        &self,
        deadline: u64,
        thread: Uuid,
        message: Uuid,
        version: u64,
        text: &str,
    ) -> Outcome<Reply> {
        let mut store = self.threads()?;
        check(deadline)?;
        conversation::check_text(text)?;
        let quota = self.shared.threads_quota;
        let message = store
            .edit_message(&self.machine, thread, message, version, text, quota)
            .map_err(|e| e.code())?;
        drop(store);
        self.shared.control.signal();
        Ok(Reply::ThreadMessage { message })
    }

    pub(super) fn thread_message_remove(
        &self,
        deadline: u64,
        thread: Uuid,
        message: Uuid,
    ) -> Outcome<Reply> {
        let mut store = self.threads()?;
        check(deadline)?;
        let message = store
            .remove_message(&self.machine, thread, message)
            .map_err(|e| e.code())?;
        drop(store);
        self.shared.control.signal();
        Ok(Reply::ThreadMessage { message })
    }

    pub(super) fn thread_queue_clear(
        &self,
        deadline: u64,
        thread: Uuid,
        version: u64,
    ) -> Outcome<Reply> {
        let mut store = self.threads()?;
        check(deadline)?;
        store
            .clear_queue(&self.machine, thread, version)
            .map_err(|e| e.code())?;
        let queue = store.thread_queue(thread, 0).map_err(|e| e.code())?;
        drop(store);
        self.shared.control.signal();
        Ok(Reply::ThreadQueue { queue })
    }

    pub(super) fn thread_queue_resume(
        &self,
        deadline: u64,
        thread: Uuid,
        version: u64,
    ) -> Outcome<Reply> {
        let mut store = self.threads()?;
        check(deadline)?;
        let quota = self.shared.threads_quota;
        let record = store.thread(thread).map_err(|e| e.code())?;
        conversation::allowed(self.shared, &record)?;
        store
            .resume_queue(&self.machine, thread, version, quota)
            .map_err(|e| e.code())?;
        drop(store);
        conversation::next(self.shared, thread);
        let queue = self.threads()?.thread_queue(thread, 0);
        let queue = queue.map_err(|e| e.code())?;
        Ok(Reply::ThreadQueue { queue })
    }

    pub(super) fn thread_queue(
        &self,
        conn: &UnixStream,
        deadline: u64,
        thread: Uuid,
        after: u64,
        seen: Option<u64>,
        wait_ms: u32,
    ) -> Outcome<Reply> {
        if wait_ms > v2::MAX_WAIT_MS || after > i64::MAX as u64 {
            return Err("invalid_request");
        }
        let wait = (wait_ms as u64).min(deadline.saturating_sub(now()?));
        let until = Instant::now() + Duration::from_millis(wait);
        let key = (self.principal.clone(), String::new(), Uuid::now_v7());
        let read = || {
            check(deadline)?;
            let queue = self.threads()?.thread_queue(thread, after);
            queue.map_err(|e| e.code())
        };
        let found = self.shared.control.wait(conn, key, until, || {
            let queue = read()?;
            let new = seen != Some(queue.version);
            Ok(new.then_some(Reply::ThreadQueue { queue }))
        })?;
        match found {
            Some(reply) => Ok(reply),
            None => Ok(Reply::ThreadQueue { queue: read()? }),
        }
    }
}

impl Session<'_> {
    pub(super) fn thread_context(
        &self,
        conn: &UnixStream,
        deadline: u64,
        thread: Uuid,
        command: poimen_protocol::v2::context::Command,
    ) -> Outcome<Reply> {
        use crate::server::{delegation, mcp};
        use poimen_protocol::delegation::DelegationRequest;
        use poimen_protocol::v2::context::{Command, MAX_BYTES, MAX_ITEMS};
        use std::io::Read;
        if self.client {
            return Err("forbidden");
        }
        let record = self.threads()?.thread(thread).map_err(|e| e.code())?;
        self.operator(&record.resource.workspace)?;
        let attempt = match &command {
            Command::Preview { .. } => None,
            Command::Status { attempt }
            | Command::ApproveLibrary { attempt, .. }
            | Command::Approve { attempt, .. }
            | Command::Fetch { attempt, .. }
            | Command::Revoke { attempt } => Some(*attempt),
        };
        let context = if let Some(id) = attempt {
            let c = self.threads()?.context(id)?;
            let s = &c.scope;
            if s.thread != thread || s.workspace != record.resource.workspace {
                return Err("forbidden");
            }
            let library_node = match &command {
                Command::ApproveLibrary { node, .. } => Some(node.clone()),
                _ => None,
            };
            match command {
                Command::ApproveLibrary {
                    ticket: Some(ticket),
                    when_busy,
                    confirm,
                    node,
                    ..
                } => {
                    let policy = limits(
                        self.shared.cfg.owner_uid,
                        record.role.as_deref(),
                        &record.cwd,
                    )?;
                    let ceiling = record
                        .mode
                        .map(level)
                        .unwrap_or(policy.ceiling)
                        .min(policy.ceiling);
                    check(deadline)?;
                    self.threads()?.bind_flow_remote(
                        ticket,
                        s,
                        &confirm,
                        &node,
                        ceiling.as_str(),
                        when_busy.as_deref(),
                    )?;
                    let _ = self.shared.flow_wake.try_send(());
                }
                Command::ApproveLibrary {
                    when_busy: Some(_),
                    ticket: None,
                    ..
                } => return Err("invalid_request"),
                Command::ApproveLibrary { confirm, .. } | Command::Approve { confirm, .. } => {
                    let limits = thread_limits(self.shared.cfg.owner_uid, &record)?;
                    let ceiling = record
                        .mode
                        .map(level)
                        .unwrap_or(limits.ceiling)
                        .min(limits.ceiling);
                    check(deadline)?;
                    if let Err((code, message)) = mcp::context_launch(
                        self.shared,
                        s,
                        &confirm,
                        ceiling.as_str(),
                        library_node,
                        None,
                    ) {
                        return Ok(Reply::Error {
                            code: code.into(),
                            message,
                            decision: None,
                        });
                    }
                }
                Command::Revoke { .. } => {
                    self.threads()?.revoke_context(s)?;
                    if c.state != "preview" {
                        let _ = mcp::assignment_cancel(
                            self.shared,
                            s.workspace.parse().map_err(|_| "invalid_request")?,
                            s.assignment.to_string(),
                            Some("context_revoked".into()),
                        );
                        let _ = delegation::call_peer(
                            self.shared,
                            &s.machine,
                            &DelegationRequest::ContextRevoke {
                                scope: Box::new(s.clone()),
                            },
                        );
                    }
                }
                Command::Fetch { path, .. } => delegation::context::fetch(self.shared, &c, path)?,
                Command::Status { .. } => {
                    if c.result.is_none() && c.state != "preview" && c.state != "revoked" {
                        let _ = delegation::context::collect(self.shared, s);
                    }
                }
                Command::Preview { .. } => unreachable!(),
            }
            self.threads()?.context(id)?
        } else {
            let Command::Preview { selection } = command else {
                unreachable!()
            };
            let origin = self
                .shared
                .netd
                .get()
                .and_then(|n| n.id())
                .ok_or("network_off")?;
            if selection.files.len() > MAX_ITEMS {
                return Err("quota_exceeded");
            }
            let git = self.git_call(conn, deadline)?;
            let base = git.context_base(&record.cwd, &selection.files)?;
            let mut files = BTreeMap::new();
            let mut left = MAX_BYTES;
            for name in &selection.files {
                let rel = crate::artifacts::validate_rel_path(name).map_err(|_| "unsafe_path")?;
                if name.split('/').any(|p| {
                    matches!(
                        p.to_ascii_lowercase().as_str(),
                        ".codex" | ".claude" | ".config" | "auth.json" | ".git-credentials"
                    )
                }) {
                    return Err("sensitive_context");
                }
                let mut data = vec![];
                let max = left.min(threads::MAX_ATTACHMENT_BYTES);
                poimen_local::open_regular_beneath(&record.cwd, &rel)
                    .map_err(|_| "missing_reference")?
                    .take(max as u64 + 1)
                    .read_to_end(&mut data)
                    .map_err(|_| "unreadable_file")?;
                if data.len() > max {
                    return Err("quota_exceeded");
                }
                left -= data.len();
                files.insert(name.clone(), data);
            }
            if !files.is_empty() && git.context_base(&record.cwd, &selection.files)? != base {
                return Err("conflict");
            }
            check(deadline)?;
            self.threads()?
                .pin_context(&origin, &record, *selection, base, files)?
        };
        Ok(Reply::ThreadContext {
            context: Box::new(context),
        })
    }
}
