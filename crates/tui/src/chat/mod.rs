//! Conversations with an agent (`:chat`). The daemon owns them; this shows
//! what the SDK reads and sends what the user decides.
mod backlink;
mod dock;
mod files;
pub(crate) use dock::{ChatDock, DockEvent};
mod form;
mod link;
mod native;
mod panel;
pub(crate) mod text;
mod view;

use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use files::Attachment;
use form::{Form, Step};
use link::{Link, Watch};
use panel::{Page, Panel};
use poimen_domain::thread::{ChoiceKind, Ending, ItemKind, ThreadChange, ThreadEvent};
use poimen_protocol::v2::git::GitPath;
use poimen_protocol::v2::threads::{
    Ask, HandoffPlan, HandoffSubmit, PermissionMode, QueuedMessage, RequestAnswer, RestoreEdge,
    RestorePlan, ThreadAccess, ThreadAccount, ThreadCheckpoints, ThreadInfo, ThreadLimit,
    ThreadQueue, ThreadRequest, ThreadUsage, TurnCheckpoint, TurnDiff,
};
use poimen_sdk::control::{Operation, Uuid};
use std::collections::BTreeMap;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use text::{Draft, clean};
pub(crate) use view::draw;

/// Bytes of the text of a conversation that stay in memory.
const KEPT: usize = 2 * 1024 * 1024;

/// What the user decided. Each has a UID that makes it safe to send again.
#[derive(Clone, Debug, PartialEq)]
enum Order {
    Create {
        source: Option<Uuid>,
        workspace: String,
        id: Uuid,
        cwd: GitPath,
        account: Option<ThreadAccount>,
        title: String,
        role: Option<String>,
        mode: Option<PermissionMode>,
    },
    Rename {
        thread: Uuid,
        title: String,
    },
    Send {
        binding: Option<native::Binding>,
        thread: Uuid,
        id: Uuid,
        vendor: Option<String>,
        text: String,
        files: Vec<Attachment>,
    },
    Answer {
        thread: Uuid,
        request: Uuid,
        id: Uuid,
        answer: RequestAnswer,
    },
    Stop {
        thread: Uuid,
        turn: Uuid,
    },
    Steer {
        binding: Option<native::Binding>,
        thread: Uuid,
        turn: Uuid,
        id: Uuid,
        text: String,
    },
    Edit {
        thread: Uuid,
        message: Uuid,
        version: u64,
        text: String,
    },
    Remove {
        thread: Uuid,
        message: Uuid,
    },
    Resume {
        thread: Uuid,
        version: u64,
    },
    /// Only reads what the agent may do.
    Access {
        thread: Uuid,
        vendor: Option<String>,
    },
    Allow {
        thread: Uuid,
        mode: PermissionMode,
    },
    /// Only reads the checkpoints of its turns (P64).
    Checkpoints {
        thread: Uuid,
    },
    /// Only reads what a turn changed.
    Diff {
        thread: Uuid,
        turn: Uuid,
    },
    /// Without `confirm` it only shows what would change (P65).
    Restore {
        thread: Uuid,
        source: Uuid,
        edge: RestoreEdge,
        confirm: Option<String>,
    },
    /// A new conversation `id` that goes on from `turn` (P66).
    Fork {
        thread: Uuid,
        id: Uuid,
        turn: Uuid,
    },
    /// Stop its agent process. The conversation stays.
    Close {
        thread: Uuid,
    },
    /// Go on once by itself when its usage limit ends (P69).
    Continue {
        thread: Uuid,
        text: Option<String>,
    },
    /// Refresh usage for the open conversation on demand (#481).
    Usage {
        thread: Uuid,
    },
    /// Without `submit` it only shows what the other provider would get (P67).
    Handoff {
        thread: Uuid,
        vendor: String,
        submit: Option<HandoffSubmit>,
    },
}
impl Order {
    fn operation(
        self,
        upload: impl FnOnce(Uuid, &[Attachment]) -> Result<Vec<Uuid>, poimen_sdk::ControlError>,
    ) -> Result<Operation, poimen_sdk::ControlError> {
        Ok(match self {
            Self::Create {
                workspace,
                id,
                cwd,
                account,
                title,
                role,
                mode,
                ..
            } => Operation::ThreadCreate {
                workspace,
                request_id: id,
                title,
                cwd,
                role,
                mode,
                account: account.map(|a| a.id),
            },
            Self::Rename { thread, title } => Operation::ThreadRename { thread, title },
            Self::Send {
                thread,
                id,
                vendor,
                text,
                files,
                ..
            } if !files.is_empty() => Operation::ThreadSendAttached {
                thread,
                request_id: id,
                vendor,
                text,
                attachments: upload(id, &files)?,
            },
            Self::Send {
                thread,
                id,
                vendor,
                text,
                ..
            } => Operation::ThreadSend {
                thread,
                request_id: id,
                vendor,
                text,
            },
            Self::Answer {
                thread,
                request,
                id,
                answer,
            } => Operation::ThreadAnswer {
                thread,
                request,
                request_id: id,
                answer,
            },
            Self::Stop { thread, turn } => Operation::ThreadInterrupt { thread, turn },
            Self::Steer {
                thread,
                turn,
                id,
                text,
                ..
            } => Operation::ThreadSteer {
                thread,
                turn,
                request_id: id,
                text,
            },
            Self::Edit {
                thread,
                message,
                version,
                text,
            } => Operation::ThreadMessageEdit {
                thread,
                message,
                version,
                text,
            },
            Self::Remove { thread, message } => Operation::ThreadMessageRemove { thread, message },
            Self::Resume { thread, version } => Operation::ThreadQueueResume { thread, version },
            Self::Access { thread, vendor } => Operation::ThreadAccess { thread, vendor },
            Self::Allow { thread, mode } => Operation::ThreadSetMode { thread, mode },
            Self::Checkpoints { thread } => Operation::ThreadCheckpoints { thread },
            Self::Diff { thread, turn } => Operation::ThreadDiff { thread, turn },
            Self::Restore {
                thread,
                source,
                edge,
                confirm,
            } => Operation::ThreadRestore {
                thread,
                source,
                edge,
                path: None,
                confirm,
            },
            Self::Fork { thread, id, turn } => Operation::ThreadFork {
                thread,
                request_id: id,
                turn: Some(turn),
                title: String::new(),
                worktree: false,
            },
            Self::Close { thread } => Operation::ThreadClose { thread },
            Self::Continue { thread, text } => Operation::ThreadContinue { thread, text },
            Self::Usage { thread } => Operation::ThreadUsage { thread },
            Self::Handoff {
                thread,
                vendor,
                submit,
            } => Operation::ThreadHandoff {
                thread,
                vendor,
                submit,
            },
        })
    }
}

/// Clickable regions recorded during `view::draw` for left-click mouse interaction (#645).
#[derive(Clone, Debug, PartialEq)]
enum ChatHit {
    TogglePresentation,
    SelectThread(Uuid),
    ClickItem(usize),
    OpenRequest,
    SelectAnswer(Choice),
    FocusComposer,
}

enum Update {
    Native(
        Uuid,
        Result<poimen_protocol::v2::native::NativeAccount, String>,
    ),
    Threads(Vec<ThreadInfo>),
    Events {
        /// There is more before the first one.
        cut: bool,
        events: Vec<ThreadEvent>,
        info: Box<ThreadInfo>,
        requests: Vec<ThreadRequest>,
        queue: Option<ThreadQueue>,
        /// What the provider reported, absent if the daemon cannot tell.
        usage: Option<Box<ThreadUsage>>,
    },
    Access(Box<ThreadAccess>),
    Usage(Box<ThreadUsage>),
    Checkpoints(Box<ThreadCheckpoints>),
    Diff(Box<TurnDiff>),
    /// What a restore would change, or what it changed if it has a backup.
    Restore(Box<RestorePlan>),
    Handoff(Box<HandoffPlan>),
    /// Whether the daemon took an order, or the code of its refusal.
    Answer(Order, Result<(), String>),
    Offline(String),
    Online,
    /// The daemon does not let it read.
    Refused(String),
}

/// Where the keyboard goes after a key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum After {
    Stay,
    Copy(String),
    Source(Uuid),
    CancelTransfer(Uuid),
    /// Closed, back to the terminal.
    Terminal,
    /// Closed with `Ctrl-\`, to the navigation.
    Navigation,
}

struct Item {
    turn: Uuid,
    id: String,
    /// `None` is the end of a turn that did not end well.
    kind: Option<ItemKind>,
    text: String,
    ending: Option<Ending>,
    /// Folded items show one line.
    open: bool,
    /// Its rows for a width, until something changes.
    rows: Vec<String>,
}
impl Item {
    fn folds(&self) -> bool {
        use ItemKind::*;
        matches!(self.kind, Some(ReasoningSummary | ToolCall | ToolResult))
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Mode {
    Read,
    Write,
    /// Which agent answers a new conversation.
    Vendor(usize),
    /// The request on the screen, the option that Enter confirms and the first
    /// line of its detail.
    Answer {
        request: Uuid,
        choice: Option<Choice>,
        top: usize,
    },
    /// The messages that wait, and the one to remove if the user is sure.
    Queue {
        at: usize,
        remove: Option<Uuid>,
    },
    /// What the agent may do, and the one of the available modes to choose.
    Access(usize),
    /// What the provider reported about tokens, context and spend (#464).
    Usage {
        top: usize,
    },
    /// What a turn changed, and what can be done from it (#463).
    Turn {
        turn: Uuid,
        top: usize,
    },
    /// What a restore would change, until the user says yes or no.
    Restore {
        turn: Uuid,
        plan: Box<RestorePlan>,
        top: usize,
    },
    /// The usage limit that stopped it, and how it can go on (#464).
    Limit,
    /// Which other provider goes on.
    Switch(usize),
    /// What the other provider gets, until the user sends it or not.
    Handoff {
        top: usize,
    },
}

/// What goes to another provider. The same request is sent again until the
/// daemon takes it, so it cannot arrive twice.
struct Handoff {
    plan: HandoffPlan,
    id: Uuid,
    draft: Draft,
}
#[derive(Clone, Copy, Debug, PartialEq)]
enum Choice {
    Option(usize),
    Reject,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Presentation {
    Terminal,
    Chat,
}

struct Talk {
    thread: Uuid,
    source: Option<Uuid>,
    seen: Option<u64>,
    native: Option<Result<poimen_protocol::v2::native::NativeAccount, String>>,
    info: Option<ThreadInfo>,
    items: Vec<Item>,
    /// Text that was not read or not kept.
    cut: bool,
    requests: Vec<ThreadRequest>,
    turn: Option<Uuid>,
    vendor: Option<String>,
    /// The item and the row of the cursor. Without it, always the end.
    spot: Option<(usize, usize)>,
    other_spot: Option<(usize, usize)>,
    presentation: Presentation,
    panel: Option<Panel>,
    mode: Mode,
    queue: Option<ThreadQueue>,
    /// The waiting message that the user changes, instead of the draft.
    editing: Option<(QueuedMessage, Draft)>,
    /// What the user filled in of a question.
    form: Option<(Uuid, Form)>,
    access: Option<ThreadAccess>,
    /// What it was read for. It is read again when this changes.
    access_of: String,
    /// The width of the rows of the items.
    columns: usize,
    /// The last usage the daemon gave, and when.
    usage: Option<(ThreadUsage, std::time::Instant)>,
    checkpoints: Option<ThreadCheckpoints>,
    /// What the turn on the screen changed, or why it cannot be read.
    diff: Option<Result<TurnDiff, String>>,
    handoff: Option<Handoff>,
}

struct Retry {
    id: Uuid,
    text: String,
    correction: bool,
    files: Vec<Attachment>,
}

struct Transfer {
    source: ThreadInfo,
    account: ThreadAccount,
    summary: Draft,
    id: Uuid,
}

pub(crate) struct Chat {
    host: String,
    account: Option<ThreadAccount>,
    transfer: Option<Transfer>,
    spots: BTreeMap<Uuid, (usize, usize)>,
    owners: BTreeMap<Uuid, ThreadAccount>,
    link: Link,
    workspace: String,
    cwd: PathBuf,
    /// The agents of the configuration that can talk here.
    vendors: Vec<String>,
    threads: Option<Vec<ThreadInfo>>,
    selected: Option<Uuid>,
    talk: Option<Talk>,
    drafts: BTreeMap<Uuid, Draft>,
    // Survives going back to the list while an upload is in progress.
    sending: BTreeMap<Uuid, String>,
    files: BTreeMap<Uuid, Vec<Attachment>>,
    /// Keep a retry tied to the exact text and file contents.
    unsure: BTreeMap<Uuid, Retry>,
    /// A conversation that is being created.
    creating: Option<Uuid>,
    note: String,
    offline: Option<String>,
    help: bool,
    open: bool,
    /// The columns and rows for the text, from the last time it was drawn.
    size: (usize, usize),
    /// Clickable regions populated on each draw (`view::draw`).
    mouse_hits: Vec<(ratatui::layout::Rect, ChatHit)>,
}

impl Chat {
    pub(crate) fn new(socket: &Path) -> Self {
        Self {
            host: String::new(),
            account: None,
            transfer: None,
            spots: BTreeMap::new(),
            owners: BTreeMap::new(),
            link: Link::new(socket.into()),
            workspace: String::new(),
            cwd: PathBuf::new(),
            vendors: vec![],
            threads: None,
            selected: None,
            talk: None,
            drafts: BTreeMap::new(),
            sending: BTreeMap::new(),
            files: BTreeMap::new(),
            unsure: BTreeMap::new(),
            creating: None,
            note: String::new(),
            offline: None,
            help: false,
            open: false,
            size: (78, 20),
            mouse_hits: Vec::new(),
        }
    }

    /// Show the conversations of a workspace. New ones work in `cwd`.
    pub(crate) fn open(&mut self, workspace: String, cwd: PathBuf, config: &poimen_config::Config) {
        let vendors = config.vendors.iter();
        self.vendors = vendors
            .filter(|(_, v)| v.acp_mode.is_some() && v.available())
            .map(|(name, _)| name.clone())
            .collect();
        self.workspace = workspace;
        self.cwd = cwd;
        self.note.clear();
        self.open = true;
        self.list();
    }

    fn list(&mut self) {
        if let Some(talk) = self.talk.take() {
            self.selected = Some(talk.thread);
            if let Some(spot) = talk.spot {
                self.spots.insert(talk.thread, spot);
            } else {
                self.spots.remove(&talk.thread);
            }
        }
        self.threads = None;
        self.help = false;
        self.watch();
    }

    fn enter(&mut self, thread: Uuid, mode: Mode) {
        self.note.clear();
        if let Some(account) = self
            .threads
            .as_ref()
            .and_then(|all| all.iter().find(|t| t.thread == thread))
            .and_then(|info| info.account.as_ref())
        {
            self.owners.entry(thread).or_insert_with(|| account.clone());
        }
        self.talk = Some(Talk {
            thread,
            source: self.link.source(thread),
            seen: None,
            native: None,
            info: None,
            items: vec![],
            cut: false,
            requests: vec![],
            turn: None,
            vendor: None,
            spot: self.spots.get(&thread).copied(),
            other_spot: None,
            presentation: Presentation::Terminal,
            panel: None,
            mode,
            queue: None,
            editing: None,
            form: None,
            access: None,
            access_of: String::new(),
            columns: 0,
            usage: None,
            checkpoints: None,
            diff: None,
            handoff: None,
        });
        self.watch();
    }

    fn watch(&mut self) {
        if !self.open {
            return;
        }
        self.offline = None;
        match &self.talk {
            Some(talk) => self.link.watch(Watch::Thread(talk.thread), talk.seen),
            None if self.transfer.is_none() => self
                .link
                .watch(Watch::Threads(self.workspace.clone()), None),
            None => {}
        }
    }

    /// Lightweight summaries of all known/open `:chat` threads for `Workspaces` and `Agents` (#644).
    pub(crate) fn thread_summaries(
        &self,
        workspace: Option<poimen_domain::topology::WorkspaceId>,
        is_chat_focused: bool,
    ) -> Vec<crate::workspace_tree::ChatThreadSummary> {
        let mut by_id: BTreeMap<Uuid, crate::workspace_tree::ChatThreadSummary> = BTreeMap::new();
        let ws = workspace.or_else(|| self.workspace.parse().ok());
        if let Some(all) = &self.threads {
            for info in all {
                let pending = info.requests as usize;
                let title = text::line(&info.title);
                let title = if title.trim().is_empty() {
                    format!("chat-{}", view::short(info.thread))
                } else {
                    title
                };
                by_id.insert(
                    info.thread,
                    crate::workspace_tree::ChatThreadSummary {
                        thread: info.thread,
                        workspace: info.workspace.parse().ok().or(ws),
                        title,
                        provider: info.vendor.clone(),
                        activity: thread_activity(&info.phase, pending),
                        pending_requests: pending,
                        is_focused: false,
                    },
                );
            }
        }
        if let Some(talk) = &self.talk {
            let pending = talk
                .requests
                .iter()
                .filter(|r| r.state == "pending")
                .count();
            let phase = talk
                .info
                .as_ref()
                .map(|i| i.phase.as_str())
                .unwrap_or("idle");
            let title = talk
                .info
                .as_ref()
                .map(|i| text::line(&i.title))
                .filter(|t| !t.trim().is_empty())
                .unwrap_or_else(|| format!("chat-{}", view::short(talk.thread)));
            let provider = talk
                .info
                .as_ref()
                .and_then(|i| i.vendor.clone())
                .or_else(|| talk.vendor.clone());
            by_id.insert(
                talk.thread,
                crate::workspace_tree::ChatThreadSummary {
                    thread: talk.thread,
                    workspace: talk
                        .info
                        .as_ref()
                        .and_then(|i| i.workspace.parse().ok())
                        .or(ws),
                    title,
                    provider,
                    activity: thread_activity(phase, pending),
                    pending_requests: pending,
                    is_focused: is_chat_focused,
                },
            );
        }
        by_id.into_values().collect()
    }

    /// Whether something changed.
    pub(crate) fn export_persisted(
        &self,
        shell_hidden: bool,
        focused_chat: bool,
    ) -> Option<crate::persistence::PersistedChatWorkspace> {
        let mut spots = self.spots.clone();
        let (active_thread, presentation) = match &self.talk {
            Some(talk) => {
                if let Some(spot) = talk.spot {
                    spots.insert(talk.thread, spot);
                }
                let pres = match talk.presentation {
                    Presentation::Terminal => "terminal",
                    Presentation::Chat => "chat",
                };
                (Some(talk.thread), pres)
            }
            None => (None, "terminal"),
        };
        let drafts: BTreeMap<Uuid, crate::persistence::PersistedDraft> = self
            .drafts
            .iter()
            .filter(|(_, d)| !d.text.is_empty())
            .map(|(&id, d)| {
                (
                    id,
                    crate::persistence::PersistedDraft {
                        text: d.text.clone(),
                        at: d.at,
                    },
                )
            })
            .collect();
        if active_thread.is_none() && spots.is_empty() && drafts.is_empty() {
            return None;
        }
        Some(crate::persistence::PersistedChatWorkspace {
            workspace: self.workspace.clone(),
            active_thread,
            presentation: presentation.to_string(),
            shell_hidden,
            focused_chat,
            spots,
            drafts,
        })
    }

    pub(crate) fn restore_persisted(
        &mut self,
        thread: Option<Uuid>,
        presentation: &str,
        spots: BTreeMap<Uuid, (usize, usize)>,
        drafts: BTreeMap<Uuid, crate::persistence::PersistedDraft>,
    ) {
        for (id, spot) in spots {
            self.spots.insert(id, spot);
        }
        for (id, draft) in drafts {
            if !draft.text.is_empty() {
                let at = draft.clamped_cursor();
                self.drafts.insert(
                    id,
                    Draft {
                        text: draft.text,
                        at,
                    },
                );
            }
        }
        if let Some(id) = thread {
            self.enter(id, Mode::Read);
            if let Some(talk) = self.talk.as_mut() {
                talk.presentation = if presentation == "chat" {
                    Presentation::Chat
                } else {
                    Presentation::Terminal
                };
            }
        }
    }

    pub(crate) fn pending_attention_items(&self) -> Vec<crate::attention::ChatAttentionSignal> {
        let Some(talk) = &self.talk else {
            return Vec::new();
        };
        let title = talk
            .info
            .as_ref()
            .and_then(|i| (!i.title.trim().is_empty()).then(|| i.title.clone()))
            .or_else(|| talk.vendor.clone())
            .unwrap_or_else(|| "Chat thread".to_string());
        talk.requests
            .iter()
            .filter(|r| r.state == "pending")
            .map(|r| {
                let (summary, is_permission) = match &r.ask {
                    Ask::Permission { title, .. } => (title.clone(), true),
                    Ask::Question { message, .. } => (message.clone(), false),
                };
                crate::attention::ChatAttentionSignal {
                    workspace: self.workspace.clone(),
                    thread: talk.thread,
                    request: r.request,
                    title: title.clone(),
                    summary,
                    is_permission,
                }
            })
            .collect()
    }

    pub(crate) fn tick(&mut self) -> bool {
        let mut any = false;
        while let Some(update) = self.link.next() {
            self.apply(update);
            any = true;
        }
        any
    }

    fn order(&mut self, order: Order) {
        // The other end lives as long as this one.
        let _ = self.link.orders.send(order);
    }

    fn apply(&mut self, update: Update) {
        match update {
            Update::Offline(why) => self.offline = Some(why),
            Update::Online => self.offline = None,
            Update::Refused(code) => {
                if self.talk.is_some() {
                    self.list();
                }
                self.threads = Some(vec![]);
                self.note = format!("Not available: {code}");
            }
            Update::Native(thread, result) => {
                if let Some(talk) = self.talk.as_mut().filter(|t| t.thread == thread) {
                    if let Ok(account) = &result
                        && let Some(backend) = &account.backend
                    {
                        talk.vendor = Some(backend.clone());
                    }
                    talk.native = Some(result);
                }
            }
            Update::Threads(mut all) => {
                // Those that wait for the user first. The others stay in order.
                all.retain(|t| t.workspace == self.workspace && self.accepts(t));
                all.sort_by_key(|t| t.requests == 0);
                if !all.iter().any(|t| Some(t.thread) == self.selected) {
                    self.selected = all.first().map(|t| t.thread);
                }
                self.threads = Some(all);
            }
            Update::Events {
                cut,
                events,
                info,
                requests,
                queue,
                usage,
            } => {
                let Some(current) = &self.talk else { return };
                if info.thread != current.thread {
                    return;
                }
                if info.workspace != self.workspace || !self.accepts(&info) {
                    self.list();
                    self.note = "Thread ownership changed. Select it again from Accounts.".into();
                    return;
                }
                if let Some(account) = &info.account {
                    self.owners
                        .entry(info.thread)
                        .or_insert_with(|| account.clone());
                }
                if let Some(talk) = &mut self.talk {
                    if let Some(last) = events.last() {
                        talk.seen = Some(last.seq);
                    }
                    if usage.is_some() {
                        talk.usage = usage.map(|u| (*u, std::time::Instant::now()));
                    }
                    talk.read(cut, events);
                    if let Mode::Answer { request, .. } = talk.mode
                        && !requests.iter().any(|r| r.request == request)
                    {
                        talk.mode = Mode::Read;
                        self.note = "That request does not wait any more".into();
                    }
                    talk.info = Some(*info);
                    if talk.mode == Mode::Limit && talk.limit().is_none() {
                        talk.mode = Mode::Read;
                        self.note = "The usage limit does not stop it any more".into();
                    }
                    talk.requests = requests;
                    talk.queue = queue;
                    let asks = |id: &Uuid| talk.requests.iter().any(|r| r.request == *id);
                    if !talk.form.as_ref().is_some_and(|(id, _)| asks(id)) {
                        talk.form = None;
                    }
                    if talk.queue.is_none() && matches!(talk.mode, Mode::Queue { .. }) {
                        talk.mode = Mode::Read;
                        self.note = "The queue is empty".into();
                    }
                }
                self.read_access(false);
            }
            Update::Access(access) => {
                if let Some(talk) = self.talk.as_mut().filter(|t| t.thread == access.thread) {
                    if let Mode::Access(at) = &mut talk.mode
                        && talk.access.as_ref().map(|a| &a.available) != Some(&access.available)
                    {
                        let now = access
                            .available
                            .iter()
                            .position(|m| Some(*m) == access.mode);
                        *at = now.unwrap_or(0);
                    }
                    talk.access = Some(*access);
                }
            }
            Update::Usage(usage) => {
                if let Some(talk) = self.talk.as_mut().filter(|t| t.thread == usage.thread) {
                    talk.usage = Some((*usage, std::time::Instant::now()));
                }
            }
            Update::Checkpoints(points) => {
                if let Some(talk) = self.talk.as_mut().filter(|t| t.thread == points.thread) {
                    talk.checkpoints = Some(*points);
                }
            }
            Update::Diff(diff) => {
                if let Some(talk) = self.talk.as_mut().filter(|t| t.thread == diff.thread)
                    && matches!(talk.mode, Mode::Turn { turn, .. } if turn == diff.turn)
                {
                    talk.diff = Some(Ok(*diff));
                }
            }
            Update::Restore(plan) => {
                let Some(talk) = self.talk.as_mut().filter(|t| t.thread == plan.thread) else {
                    return;
                };
                let turn = match talk.mode {
                    Mode::Turn { turn, .. } | Mode::Restore { turn, .. } => Some(turn),
                    _ => None,
                };
                if plan.backup.is_none() {
                    // A preview for a view that the user already left is not shown.
                    if let Some(turn) = turn {
                        talk.mode = Mode::Restore { turn, plan, top: 0 };
                    }
                    return;
                }
                // The files changed: say so wherever the user is now.
                self.note = match plan.edge {
                    RestoreEdge::Undo => "Undone. u undoes this too".into(),
                    _ => "Restored. u undoes it".into(),
                };
                let thread = plan.thread;
                self.order(Order::Checkpoints { thread });
            }
            Update::Handoff(plan) => {
                if let Some(talk) = self.talk.as_mut().filter(|t| t.thread == plan.thread)
                    && matches!(talk.mode, Mode::Limit | Mode::Switch(_))
                {
                    let mut draft = Draft::default();
                    draft.insert(&plan.context);
                    let id = Uuid::now_v7();
                    talk.handoff = Some(Handoff {
                        plan: *plan,
                        id,
                        draft,
                    });
                    talk.mode = Mode::Handoff { top: 0 };
                }
            }
            Update::Answer(order, result) => self.answered(order, result),
        }
    }

    fn accepts(&self, info: &ThreadInfo) -> bool {
        self.account
            .iter()
            .chain(self.owners.get(&info.thread))
            .all(|expected| same_account(Some(expected), info.account.as_ref()))
    }

    /// Ask what the agent may do, if `again` or if it can be something else now.
    fn read_access(&mut self, again: bool) {
        let Some(talk) = &mut self.talk else { return };
        let Some(info) = &talk.info else { return };
        let vendor = info.vendor.as_ref().or(talk.vendor.as_ref()).cloned();
        let now = (&info.phase, &info.reason, info.agent, talk.turn);
        let of = format!("{:?}", (&vendor, info.mode, now));
        if again || talk.access_of != of {
            talk.access_of = of;
            let thread = talk.thread;
            self.order(Order::Access { thread, vendor });
        }
    }

    fn answered(&mut self, order: Order, result: Result<(), String>) {
        let correction = matches!(order, Order::Steer { .. });
        let files = match &order {
            Order::Send { files, .. } => files.clone(),
            _ => Vec::new(),
        };
        match (order, result) {
            (Order::Create { id, .. }, result) => {
                if self.creating.take() != Some(id) || self.talk.is_some() {
                    return;
                }
                match result {
                    Err(why) => self.note = format!("Not created: {why}"),
                    Ok(()) => {
                        self.enter(id, Mode::Write);
                        if let Some(review) = self.transfer.take() {
                            self.drafts.insert(id, review.summary);
                        }
                        if self.account.is_none() {
                            self.choose_vendor();
                        }
                    }
                }
            }
            (
                Order::Send {
                    thread, id, text, ..
                }
                | Order::Steer {
                    thread, id, text, ..
                },
                result,
            ) => {
                self.sending.remove(&thread);
                let Err(why) = result else {
                    return;
                };
                // What was written meanwhile goes after it.
                let draft = self.drafts.entry(thread).or_default();
                draft.text.insert_str(0, &text);
                draft.at += text.len();
                if !files.is_empty() {
                    self.files.insert(thread, files.clone());
                }
                self.unsure.insert(
                    thread,
                    Retry {
                        id,
                        text,
                        correction,
                        files,
                    },
                );
                self.note = match &*why {
                    "steering_unsupported" => "This agent takes no corrections".into(),
                    why => format!("Not sent: {why}"),
                };
            }
            (Order::Answer { .. }, Ok(())) => self.note = "Answered".into(),
            (Order::Answer { .. }, Err(why)) => self.note = format!("Not answered: {why}"),
            (Order::Stop { .. }, Ok(())) => self.note = "The agent was told to stop".into(),
            (Order::Stop { .. }, Err(why)) => self.note = format!("Not stopped: {why}"),
            (Order::Edit { message, .. }, result) => {
                let talk = self.talk.as_mut();
                let talk = talk.filter(|t| {
                    t.editing
                        .as_ref()
                        .is_some_and(|(m, _)| m.message == message)
                });
                match (result, talk) {
                    // The text stays where it is, for the user to decide.
                    (Err(why), _) => self.note = format!("Not changed: {why}"),
                    (Ok(()), Some(talk)) => {
                        talk.editing = None;
                        talk.mode = Mode::Read;
                        self.note = "Changed".into();
                    }
                    (Ok(()), None) => {}
                }
            }
            (Order::Remove { .. }, Ok(())) => self.note = "Removed".into(),
            (Order::Remove { .. }, Err(why)) => self.note = format!("Not removed: {why}"),
            (Order::Resume { .. }, Ok(())) => self.note = "The queue goes on".into(),
            (Order::Resume { .. }, Err(why)) => self.note = format!("Still paused: {why}"),
            (Order::Allow { mode, .. }, Ok(())) => {
                self.note = format!("From the next turn on: {}", view::level(mode).0);
            }
            (Order::Allow { .. }, Err(why)) => self.note = format!("Not changed: {why}"),
            (Order::Checkpoints { .. } | Order::Diff { .. } | Order::Restore { .. }, Ok(())) => {}
            (Order::Checkpoints { thread }, Err(why)) => {
                if let Some(talk) = self.talk.as_mut().filter(|t| t.thread == thread) {
                    talk.checkpoints = Some(ThreadCheckpoints {
                        thread,
                        backups: vec![],
                        checkpoints: vec![],
                        omitted: 0,
                    });
                }
                self.note = format!("The checkpoints cannot be read: {why}");
            }
            (Order::Diff { thread, turn }, Err(why)) => {
                if let Some(talk) = self.talk.as_mut().filter(|t| t.thread == thread)
                    && matches!(talk.mode, Mode::Turn { turn: now, .. } if now == turn)
                {
                    talk.diff = Some(Err(why));
                }
            }
            (Order::Restore { thread, .. }, Err(why)) => {
                if let Some(talk) = self.talk.as_mut().filter(|t| t.thread == thread)
                    && let Mode::Restore { turn, .. } = talk.mode
                {
                    talk.mode = Mode::Turn { turn, top: 0 };
                }
                self.note = format!("Not restored: {why}");
            }
            (Order::Fork { thread, id, .. }, Ok(())) => {
                if self.talk.as_ref().is_some_and(|t| t.thread == thread) {
                    self.enter(id, Mode::Read);
                    self.note =
                        "A new conversation from that turn. The other one did not change".into();
                }
            }
            (Order::Fork { .. }, Err(why)) => self.note = format!("Not forked: {why}"),
            (Order::Rename { .. }, Ok(())) => self.note = "Conversation renamed".into(),
            (Order::Rename { .. }, Err(why)) => self.note = format!("Not renamed: {why}"),
            (Order::Close { thread }, Ok(())) => {
                if self
                    .talk
                    .as_ref()
                    .is_some_and(|t| t.thread == thread && t.mode == Mode::Read)
                {
                    self.note = "Agent close requested. Conversation history kept".into();
                }
            }
            (Order::Close { .. }, Err(why)) => {
                self.note = format!("Its agent did not close: {why}")
            }
            (Order::Continue { .. }, Ok(())) => {
                self.note = "It goes on by itself once, when the limit ends".into();
            }
            (Order::Continue { .. }, Err(why)) => self.note = format!("Not scheduled: {why}"),
            (Order::Handoff { submit: None, .. }, Ok(())) => {}
            (Order::Handoff { submit: None, .. }, Err(why)) => {
                self.note = format!("Cannot switch: {why}");
            }
            (
                Order::Handoff {
                    thread,
                    vendor,
                    submit: Some(_),
                },
                result,
            ) => match result {
                Err(why) => self.note = format!("Not switched: {why}"),
                Ok(()) => {
                    if let Some(talk) = self.talk.as_mut().filter(|t| t.thread == thread) {
                        talk.handoff = None;
                        talk.mode = Mode::Read;
                    }
                    self.note = format!("{} answers from now on", text::line(&vendor));
                }
            },
            (Order::Usage { .. }, _) => {}
            (Order::Access { .. }, Ok(())) => {}
            (Order::Access { thread, .. }, Err(why)) => {
                if let Some(talk) = self.talk.as_mut().filter(|t| t.thread == thread) {
                    talk.access = None;
                    if matches!(talk.mode, Mode::Access(_)) {
                        talk.mode = Mode::Read;
                        self.note = format!("Its permissions cannot be read: {why}");
                    }
                }
            }
        }
    }

    /// Everything that happens in the terminal while the chat is open.
    pub(crate) fn event(&mut self, event: &Event) -> After {
        match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => return self.key(*key),
            Event::Paste(text) => self.paste(text),
            Event::Mouse(mouse) => return self.handle_mouse(*mouse),
            _ => {}
        }
        After::Stay
    }

    fn handle_mouse(&mut self, mouse: MouseEvent) -> After {
        match mouse.kind {
            MouseEventKind::ScrollDown => {
                self.scroll(true);
                After::Stay
            }
            MouseEventKind::ScrollUp => {
                self.scroll(false);
                After::Stay
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if self.help {
                    self.help = false;
                    return After::Stay;
                }
                let hit = self
                    .mouse_hits
                    .iter()
                    .rev()
                    .find(|(r, _)| {
                        r.width > 0
                            && r.height > 0
                            && mouse.column >= r.x
                            && mouse.column < r.x.saturating_add(r.width)
                            && mouse.row >= r.y
                            && mouse.row < r.y.saturating_add(r.height)
                    })
                    .map(|(_, h)| h.clone());
                let Some(hit) = hit else {
                    return After::Stay;
                };
                match hit {
                    ChatHit::TogglePresentation => self.key(KeyEvent::from(KeyCode::Tab)),
                    ChatHit::SelectThread(thread) => {
                        if self.talk.is_none() {
                            if self.selected == Some(thread) {
                                self.enter(thread, Mode::Read);
                            } else {
                                self.selected = Some(thread);
                            }
                        }
                        After::Stay
                    }
                    ChatHit::ClickItem(idx) => {
                        if let Some(talk) = self.talk.as_mut()
                            && idx < talk.items.len()
                        {
                            talk.spot = Some((idx, 0));
                            if talk.items[idx].folds() {
                                talk.items[idx].open = !talk.items[idx].open;
                                talk.columns = 0;
                            }
                        }
                        After::Stay
                    }
                    ChatHit::OpenRequest => {
                        if let Some(talk) = self.talk.as_mut()
                            && let Some(first) = talk.requests.first()
                        {
                            talk.mode = Mode::Answer {
                                request: first.request,
                                choice: None,
                                top: 0,
                            };
                        }
                        After::Stay
                    }
                    ChatHit::SelectAnswer(chosen) => {
                        let already = matches!(
                            self.talk.as_ref().map(|t| &t.mode),
                            Some(Mode::Answer { choice: Some(c), .. }) if *c == chosen
                        );
                        if already {
                            return self.key(KeyEvent::from(KeyCode::Enter));
                        }
                        if let Some(Talk {
                            mode: Mode::Answer { choice, .. },
                            ..
                        }) = self.talk.as_mut()
                        {
                            *choice = Some(chosen);
                        }
                        After::Stay
                    }
                    ChatHit::FocusComposer => {
                        if let Some(talk) = self.talk.as_mut()
                            && talk.mode == Mode::Read
                        {
                            talk.mode = Mode::Write;
                        }
                        After::Stay
                    }
                }
            }
            _ => After::Stay,
        }
    }

    /// Text from the clipboard. It never acts as keys.
    fn paste(&mut self, text: &str) {
        if let Some(review) = &mut self.transfer {
            if self.creating.is_none() {
                review.summary.insert(text);
            }
            return;
        }
        if self.help {
            return;
        }
        if let Some(panel) = self.talk.as_mut().and_then(|talk| talk.panel.as_mut()) {
            panel.insert(text);
            return;
        }
        match &mut self.talk {
            Some(talk) if talk.mode == Mode::Write => {
                match (&mut talk.editing, &mut talk.handoff) {
                    (Some((_, draft)), _) | (None, Some(Handoff { draft, .. })) => {
                        draft.insert(text)
                    }
                    (None, None) => self.drafts.entry(talk.thread).or_default().insert(text),
                }
            }
            Some(Talk {
                mode: Mode::Answer { .. },
                form: Some((_, form)),
                ..
            }) => form.paste(text),
            _ => self.note = "Press i before you paste a message".into(),
        }
    }

    fn scroll(&mut self, down: bool) {
        if self.help {
            return;
        }
        let by = if down { 3 } else { -3 };
        if let Some(panel) = self.talk.as_mut().and_then(|talk| talk.panel.as_mut()) {
            panel.step(by);
            return;
        }
        match &mut self.talk {
            Some(Talk {
                mode:
                    Mode::Usage { top }
                    | Mode::Turn { top, .. }
                    | Mode::Restore { top, .. }
                    | Mode::Handoff { top },
                ..
            }) => {
                *top = top.saturating_add_signed(by);
            }
            Some(talk) => talk.step(by, self.size),
            None => self.select(by.signum()),
        }
    }

    fn key(&mut self, key: KeyEvent) -> After {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        if control && matches!(key.code, KeyCode::Char('\\' | '4')) {
            return After::Navigation;
        }
        if self.transfer.is_some() {
            return self.review_key(key);
        }
        if self.help {
            self.help = false;
            return After::Stay;
        }
        self.note.clear();
        let Some(talk) = &mut self.talk else {
            return self.list_key(key.code, control);
        };
        if talk.panel.is_some() {
            return self.panel_key(key);
        }
        if matches!(talk.mode, Mode::Read | Mode::Write)
            && talk.editing.is_none()
            && talk.handoff.is_none()
        {
            if key.code == KeyCode::F(1) && key.modifiers.is_empty() {
                talk.panel = Some(Panel::new(Page::Actions));
                return After::Stay;
            }
            if key.code == KeyCode::Tab && key.modifiers.is_empty() {
                talk.switch_view();
                return After::Stay;
            }
            if control && key.code == KeyCode::Char('o') {
                self.open_files();
                return After::Stay;
            }
        }
        if control && key.code == KeyCode::Char('c') {
            self.stop();
            return After::Stay;
        }
        if talk.mode == Mode::Read
            && (key.modifiers - KeyModifiers::SHIFT).is_empty()
            && key.code == KeyCode::Char('B')
            && let Some(id) = talk.source
        {
            return After::Source(id);
        }
        match talk.mode {
            Mode::Write => self.write_key(key.code, key.modifiers),
            Mode::Vendor(_) => self.vendor_key(key.code),
            Mode::Answer { .. } => self.answer_key(key.code),
            Mode::Queue { .. } => self.queue_key(key.code),
            Mode::Access(_) => self.access_key(key.code),
            Mode::Usage { ref mut top } => {
                let page = view::usage_page(self.size.1);
                match key.code {
                    KeyCode::Esc | KeyCode::Char('q' | 'U') => talk.mode = Mode::Read,
                    KeyCode::Char('j') | KeyCode::Down => *top = top.saturating_add(1),
                    KeyCode::Char('k') | KeyCode::Up => *top = top.saturating_sub(1),
                    KeyCode::PageDown | KeyCode::Char(' ') => *top = top.saturating_add(page),
                    KeyCode::PageUp => *top = top.saturating_sub(page),
                    KeyCode::Home | KeyCode::Char('g') => *top = 0,
                    KeyCode::End | KeyCode::Char('G') => *top = usize::MAX,
                    _ => {}
                }
            }
            Mode::Turn { .. } => self.turn_key(key.code),
            Mode::Restore { .. } => self.restore_key(key.code),
            Mode::Limit => self.limit_key(key.code),
            Mode::Switch(_) => self.switch_key(key.code),
            Mode::Handoff { .. } => self.handoff_key(key.code),
            Mode::Read if !control => return self.read_key(key.code),
            Mode::Read => {}
        }
        After::Stay
    }

    fn list_key(&mut self, code: KeyCode, control: bool) -> After {
        match code {
            KeyCode::Esc | KeyCode::Char('q') => return After::Terminal,
            _ if control => {}
            KeyCode::Char('j') | KeyCode::Down => self.select(1),
            KeyCode::Char('k') | KeyCode::Up => self.select(-1),
            KeyCode::Char('?') => self.help = true,
            KeyCode::Enter => {
                if let Some(thread) = self.selected {
                    self.enter(thread, Mode::Read);
                }
            }
            KeyCode::Char('n') if self.creating.is_none() => self.create(),
            _ => {}
        }
        After::Stay
    }

    fn select(&mut self, by: isize) {
        let all = self.threads.as_deref().unwrap_or_default();
        let now = all.iter().position(|t| Some(t.thread) == self.selected);
        let next = now.unwrap_or(0).saturating_add_signed(by);
        let next = next.min(all.len().saturating_sub(1));
        self.selected = all.get(next).map(|t| t.thread);
    }

    fn create(&mut self) {
        if self.account.is_none() && self.vendors.is_empty() {
            self.note = "No agent can chat yet: install an ACP adapter".into();
            return;
        }
        let id = Uuid::now_v7();
        self.creating = Some(id);
        self.note = "Creating".into();
        self.order(Order::Create {
            source: None,
            workspace: self.workspace.clone(),
            id,
            cwd: GitPath::new(self.cwd.as_os_str().as_bytes()),
            title: String::new(),
            role: None,
            mode: None,
            account: self.account.clone(),
        });
    }

    fn review_key(&mut self, key: KeyEvent) -> After {
        let review = self.transfer.as_mut().unwrap();
        if self.creating.is_some() {
            return After::Stay;
        }
        let draft = &mut review.summary;
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => {
                let source = review.source.thread;
                self.transfer = None;
                return After::CancelTransfer(source);
            }
            KeyCode::Char('s') if control => {
                if draft.text.trim().is_empty() {
                    self.note = "Write the summary before accepting it.".into();
                } else {
                    let order = Order::Create {
                        source: Some(review.source.thread),
                        workspace: review.source.workspace.clone(),
                        id: review.id,
                        title: format!("{TRANSFER_TITLE}{}", review.source.thread),
                        cwd: review.source.cwd.clone(),
                        account: Some(review.account.clone()),
                        role: review.source.role.clone(),
                        mode: review.source.mode,
                    };
                    self.creating = Some(review.id);
                    self.note = "Creating linked thread".into();
                    self.order(order);
                }
            }
            KeyCode::Char(c) if !control && !key.modifiers.contains(KeyModifiers::ALT) => {
                draft.insert(c.encode_utf8(&mut [0; 4]))
            }
            KeyCode::Enter => draft.insert("\n"),
            KeyCode::Backspace => draft.erase(),
            KeyCode::Delete => draft.delete(),
            KeyCode::Left => draft.left(),
            KeyCode::Right => draft.right(),
            KeyCode::Up => draft.go(self.size.0, -1, None),
            KeyCode::Down => draft.go(self.size.0, 1, None),
            KeyCode::Home => draft.go(self.size.0, 0, Some(0)),
            KeyCode::End => draft.go(self.size.0, 0, Some(usize::MAX)),
            _ => {}
        }
        After::Stay
    }

    /// The only one there is, or let the user pick.
    fn choose_vendor(&mut self) {
        if let Some(talk) = &mut self.talk {
            if self.account.is_some()
                || talk
                    .info
                    .as_ref()
                    .and_then(|i| i.account.as_ref())
                    .is_some_and(|a| matches!(a.provider.as_str(), "claude" | "codex"))
            {
                return;
            }
            match &self.vendors[..] {
                [] => self.note = "No agent can chat yet: install an ACP adapter".into(),
                [one] => talk.vendor = Some(one.clone()),
                _ => talk.mode = Mode::Vendor(0),
            }
        }
        self.read_access(false);
    }

    fn vendor_key(&mut self, code: KeyCode) {
        let Some(talk) = &mut self.talk else { return };
        let Mode::Vendor(at) = &mut talk.mode else {
            return;
        };
        match code {
            KeyCode::Char('j') | KeyCode::Down => *at = (*at + 1).min(self.vendors.len() - 1),
            KeyCode::Char('k') | KeyCode::Up => *at = at.saturating_sub(1),
            KeyCode::Enter => {
                talk.vendor = self.vendors.get(*at).cloned();
                talk.mode = Mode::Write;
                self.read_access(false);
            }
            KeyCode::Esc => talk.mode = Mode::Read,
            _ => {}
        }
    }

    pub(crate) fn clipboard_note(&mut self, message: String) {
        self.note = message;
    }

    fn read_key(&mut self, code: KeyCode) -> After {
        let size = self.size;
        let Some(talk) = &mut self.talk else {
            return After::Stay;
        };
        let page = size.1.max(2) as isize - 1;
        match code {
            KeyCode::Esc | KeyCode::Char('q') => self.list(),
            KeyCode::Char('?') => self.help = true,
            KeyCode::Char(':') => talk.panel = Some(Panel::new(Page::Actions)),
            KeyCode::Char('/') => talk.panel = Some(Panel::turns(talk)),
            KeyCode::Char('A') => self.open_files(),
            KeyCode::Tab => talk.switch_view(),
            KeyCode::Char('r') => talk.panel = Some(Panel::new(Page::Rename)),
            KeyCode::Char('X') => talk.panel = Some(Panel::new(Page::Close)),
            KeyCode::Char('y' | 'R') => {
                let item = match talk.spot {
                    Some((at, _)) => talk.items.get(at),
                    None => talk.items.iter().rev().find(|i| !i.text.is_empty()),
                };
                let Some(item) = item.filter(|i| !i.text.is_empty()) else {
                    self.note = "Move to a message with j/k or / first".into();
                    return After::Stay;
                };
                if code == KeyCode::Char('y') {
                    return After::Copy(item.text.clone());
                }
                let draft = self.drafts.entry(talk.thread).or_default();
                let mut quote: String = item.text.chars().take(2048).collect();
                if quote.len() < item.text.len() {
                    quote.push_str("...");
                }
                let quote = quote.replace('\n', "\n> ");
                if draft.at > 0 && !draft.text[..draft.at].ends_with('\n') {
                    draft.insert("\n");
                }
                draft.insert(&format!("> {quote}\n"));
                talk.mode = Mode::Write;
            }
            KeyCode::Char('i') => talk.mode = Mode::Write,
            KeyCode::Char('Q') if talk.queue.is_some() => {
                talk.mode = Mode::Queue {
                    at: 0,
                    remove: None,
                }
            }
            KeyCode::Char('Q') => self.note = "Nothing waits in the queue".into(),
            KeyCode::Char('U') => {
                talk.mode = Mode::Usage { top: 0 };
                let thread = talk.thread;
                self.order(Order::Usage { thread });
            }
            KeyCode::Char('d') => match talk.focused() {
                Some(turn) => {
                    talk.mode = Mode::Turn { turn, top: 0 };
                    talk.diff = None;
                    let thread = talk.thread;
                    self.order(Order::Checkpoints { thread });
                    self.order(Order::Diff { thread, turn });
                }
                None => self.note = "No turn yet".into(),
            },
            KeyCode::Char('f') => self.fork(),
            KeyCode::Char('L') => match talk.limit() {
                Some(_) => talk.mode = Mode::Limit,
                None => self.note = "No usage limit stopped this conversation".into(),
            },
            KeyCode::Char('M') => {
                let access = talk.access.as_ref();
                let now = access.and_then(|a| a.available.iter().position(|m| Some(*m) == a.mode));
                talk.mode = Mode::Access(now.unwrap_or(0));
                // The configuration may have changed.
                self.read_access(true);
            }
            KeyCode::Char('a') => match talk.requests.first() {
                Some(first) => {
                    if let Ask::Question { schema, .. } = &first.ask
                        && talk
                            .form
                            .as_ref()
                            .is_none_or(|(id, _)| *id != first.request)
                    {
                        talk.form = Form::new(schema).map(|form| (first.request, form));
                    }
                    talk.mode = Mode::Answer {
                        request: first.request,
                        choice: None,
                        top: 0,
                    }
                }
                None => self.note = "The agent asks nothing".into(),
            },
            KeyCode::Char('j') | KeyCode::Down => talk.step(1, size),
            KeyCode::Char('k') | KeyCode::Up => talk.step(-1, size),
            KeyCode::PageDown | KeyCode::Char(' ') => talk.step(page, size),
            KeyCode::PageUp => talk.step(-page, size),
            KeyCode::Char('g') | KeyCode::Home => talk.spot = Some((0, 0)),
            KeyCode::Char('G') | KeyCode::End => talk.spot = None,
            KeyCode::Enter => {
                let at = talk.spot.map(|(item, _)| item);
                let last = talk.items.iter().rposition(Item::folds);
                if let Some(item) = at.or(last).and_then(|at| talk.items.get_mut(at))
                    && item.folds()
                {
                    item.open = !item.open;
                    item.rows.clear();
                    if at.is_some() {
                        talk.spot = at.map(|at| (at, 0));
                    }
                }
            }
            _ => {}
        }
        After::Stay
    }

    fn write_key(&mut self, code: KeyCode, modifiers: KeyModifiers) {
        let Some(talk) = &mut self.talk else { return };
        let handing = talk.handoff.is_some();
        let most = self.size.0.saturating_sub(talk.prompt().len()).max(1);
        let editing = talk.editing.is_some() || handing;
        let draft = match (&mut talk.editing, &mut talk.handoff) {
            (Some((_, draft)), _) | (None, Some(Handoff { draft, .. })) => draft,
            (None, None) => self.drafts.entry(talk.thread).or_default(),
        };
        let control = modifiers.contains(KeyModifiers::CONTROL);
        let alt = modifiers.contains(KeyModifiers::ALT);
        match code {
            // Back to what the other provider gets, to read it again.
            KeyCode::Esc if handing => talk.mode = Mode::Handoff { top: 0 },
            KeyCode::Enter if handing => draft.insert("\n"),
            KeyCode::Esc => {
                talk.editing = None;
                talk.mode = Mode::Read;
            }
            KeyCode::Char('t') if control && !editing => self.send(true),
            KeyCode::Enter if alt || modifiers.contains(KeyModifiers::SHIFT) => draft.insert("\n"),
            KeyCode::Char('j') if control => draft.insert("\n"),
            KeyCode::Enter if editing => self.change(),
            KeyCode::Enter => self.send(false),
            KeyCode::Char('u') if control => *draft = Draft::default(),
            KeyCode::Char('a') if control => draft.go(most, 0, Some(0)),
            KeyCode::Char('e') if control => draft.go(most, 0, Some(usize::MAX)),
            KeyCode::Char(c) if !control && !alt => draft.insert(c.encode_utf8(&mut [0; 4])),
            KeyCode::Backspace => draft.erase(),
            KeyCode::Delete => draft.delete(),
            KeyCode::Left => draft.left(),
            KeyCode::Right => draft.right(),
            KeyCode::Up => draft.go(most, -1, None),
            KeyCode::Down => draft.go(most, 1, None),
            KeyCode::Home => draft.go(most, 0, Some(0)),
            KeyCode::End => draft.go(most, 0, Some(usize::MAX)),
            _ => {}
        }
    }

    /// The changes of a turn. Its checkpoints say what can be restored.
    fn turn_key(&mut self, code: KeyCode) {
        let page = view::usage_page(self.size.1);
        let Some(talk) = &mut self.talk else { return };
        let Mode::Turn { turn, top } = &mut talk.mode else {
            return;
        };
        let turn = *turn;
        let (edge, at, side) = match code {
            KeyCode::Esc | KeyCode::Char('q' | 'd') => {
                talk.mode = Mode::Read;
                return;
            }
            KeyCode::Char('j') | KeyCode::Down => return *top = top.saturating_add(1),
            KeyCode::Char('k') | KeyCode::Up => return *top = top.saturating_sub(1),
            KeyCode::PageDown | KeyCode::Char(' ') => return *top = top.saturating_add(page),
            KeyCode::PageUp => return *top = top.saturating_sub(page),
            KeyCode::Home | KeyCode::Char('g') => return *top = 0,
            KeyCode::End | KeyCode::Char('G') => return *top = usize::MAX,
            KeyCode::Char('f') => return self.fork(),
            KeyCode::Char('r') => (RestoreEdge::Start, "start", "before"),
            KeyCode::Char('R') => (RestoreEdge::End, "end", "after"),
            KeyCode::Char('u') => (RestoreEdge::Undo, "", ""),
            _ => return,
        };
        let thread = talk.thread;
        let Some(points) = &talk.checkpoints else {
            self.note = "Still loading".into();
            return;
        };
        let source = if edge == RestoreEdge::Undo {
            match points.backups.first() {
                Some(backup) => *backup,
                None => {
                    self.note = "No restore to undo in this conversation".into();
                    return;
                }
            }
        } else {
            match talk.point(turn, at) {
                Some(p) if p.state == "saved" => turn,
                found => {
                    let state = found.map_or("none", |p| &p.state);
                    self.note =
                        format!("No checkpoint {side} this turn ({state}): nothing to restore");
                    return;
                }
            }
        };
        self.order(Order::Restore {
            thread,
            source,
            edge,
            confirm: None,
        });
    }

    /// Only `y` restores the exact preview on the screen.
    fn restore_key(&mut self, code: KeyCode) {
        let page = view::usage_page(self.size.1);
        let Some(talk) = &mut self.talk else { return };
        let Mode::Restore { turn, plan, top } = &mut talk.mode else {
            return;
        };
        match code {
            KeyCode::Char('y') => {
                let order = Order::Restore {
                    thread: plan.thread,
                    source: plan.source,
                    edge: plan.edge,
                    confirm: Some(plan.confirm.clone()),
                };
                // Out of the preview, so a second y cannot send it again.
                talk.mode = Mode::Turn {
                    turn: *turn,
                    top: 0,
                };
                self.note = "Restoring".into();
                self.order(order);
            }
            KeyCode::Char('n' | 'q') | KeyCode::Esc => {
                talk.mode = Mode::Turn {
                    turn: *turn,
                    top: 0,
                };
            }
            KeyCode::Char('j') | KeyCode::Down => *top = top.saturating_add(1),
            KeyCode::Char('k') | KeyCode::Up => *top = top.saturating_sub(1),
            KeyCode::PageDown | KeyCode::Char(' ') => *top = top.saturating_add(page),
            KeyCode::PageUp => *top = top.saturating_sub(page),
            _ => {}
        }
    }

    fn limit_key(&mut self, code: KeyCode) {
        let others = self.others();
        let Some(talk) = &mut self.talk else { return };
        let Some(limit) = talk.limit() else {
            talk.mode = Mode::Read;
            return;
        };
        let scheduled = limit.state == "scheduled";
        let ends = limit.resets_at_ms;
        let thread = talk.thread;
        match code {
            KeyCode::Esc | KeyCode::Char('q' | 'L') => talk.mode = Mode::Read,
            KeyCode::Char('c') if scheduled => self.note = "It already goes on by itself".into(),
            KeyCode::Char('c') if ends.is_none() => {
                self.note = "The provider did not say when it ends: write when you want".into();
            }
            KeyCode::Char('c') if ends.is_some_and(|at| at <= now_ms()) => {
                self.note = "The limit already ended: write when you want it to go on".into();
            }
            KeyCode::Char('c') => self.order(Order::Continue { thread, text: None }),
            KeyCode::Char('p') => match &others[..] {
                [] => self.note = "No other agent can chat here".into(),
                [one] => {
                    let vendor = one.clone();
                    self.hand_to(vendor);
                }
                _ => talk.mode = Mode::Switch(0),
            },
            _ => {}
        }
    }

    /// Ask what `vendor` would get. The open agent of this one closes first,
    /// as the screen said before the user chose.
    fn hand_to(&mut self, vendor: String) {
        let Some(talk) = &self.talk else { return };
        if talk.info.as_ref().is_some_and(|i| i.account.is_some()) {
            self.note = "Use F9 Accounts, then x to review a linked conversation.".into();
            return;
        }
        let thread = talk.thread;
        if talk.info.as_ref().is_some_and(|i| i.agent) {
            self.order(Order::Close { thread });
        }
        self.order(Order::Handoff {
            thread,
            vendor,
            submit: None,
        });
    }

    /// The agents that are not the one of this conversation.
    fn others(&self) -> Vec<String> {
        let now = self.talk.as_ref().and_then(|t| t.info.as_ref());
        let now = now.and_then(|i| i.vendor.as_ref());
        let all = self.vendors.iter().filter(|v| Some(*v) != now);
        all.cloned().collect()
    }

    fn switch_key(&mut self, code: KeyCode) {
        let others = self.others();
        let Some(talk) = &mut self.talk else { return };
        let Mode::Switch(at) = &mut talk.mode else {
            return;
        };
        match code {
            KeyCode::Char('j') | KeyCode::Down => {
                *at = (*at + 1).min(others.len().saturating_sub(1))
            }
            KeyCode::Char('k') | KeyCode::Up => *at = at.saturating_sub(1),
            KeyCode::Enter => {
                if let Some(vendor) = others.get(*at).cloned() {
                    self.hand_to(vendor);
                }
            }
            KeyCode::Esc | KeyCode::Char('q') => talk.mode = Mode::Limit,
            _ => {}
        }
    }

    /// Only `y` sends, and only the text on the screen.
    fn handoff_key(&mut self, code: KeyCode) {
        let page = view::usage_page(self.size.1);
        let Some(talk) = &mut self.talk else { return };
        let (Mode::Handoff { top }, Some(handoff)) = (&mut talk.mode, &talk.handoff) else {
            talk.mode = Mode::Read;
            return;
        };
        match code {
            KeyCode::Char('y') if handoff.draft.text.trim().is_empty() => {
                self.note = "Write what it gets first: e".into();
            }
            KeyCode::Char('y') => {
                let order = Order::Handoff {
                    thread: talk.thread,
                    vendor: handoff.plan.vendor.clone(),
                    submit: Some(HandoffSubmit {
                        request_id: handoff.id,
                        confirm: handoff.plan.confirm.clone(),
                        text: handoff.draft.text.clone(),
                    }),
                };
                self.note = "Sending".into();
                self.order(order);
            }
            KeyCode::Char('e') => talk.mode = Mode::Write,
            KeyCode::Char('n' | 'q') | KeyCode::Esc => {
                talk.handoff = None;
                talk.mode = Mode::Read;
            }
            KeyCode::Char('j') | KeyCode::Down => *top = top.saturating_add(1),
            KeyCode::Char('k') | KeyCode::Up => *top = top.saturating_sub(1),
            KeyCode::PageDown | KeyCode::Char(' ') => *top = top.saturating_add(page),
            KeyCode::PageUp => *top = top.saturating_sub(page),
            _ => {}
        }
    }

    /// A new conversation from the focused turn. This one does not change.
    fn fork(&mut self) {
        let Some(talk) = &self.talk else { return };
        let turn = match talk.mode {
            Mode::Turn { turn, .. } => Some(turn),
            _ => talk.focused(),
        };
        let Some(turn) = turn else {
            self.note = "No turn yet".into();
            return;
        };
        let (thread, id) = (talk.thread, Uuid::now_v7());
        self.note = "Forking".into();
        self.order(Order::Fork { thread, id, turn });
    }

    /// Replace the waiting message with what the user wrote.
    fn change(&mut self) {
        let Some(talk) = &self.talk else { return };
        let Some((message, draft)) = &talk.editing else {
            return;
        };
        if !draft.text.trim().is_empty() {
            self.order(Order::Edit {
                thread: talk.thread,
                message: message.message,
                version: message.version,
                text: draft.text.clone(),
            });
        }
    }

    fn access_key(&mut self, code: KeyCode) {
        let Some(talk) = &mut self.talk else { return };
        let Mode::Access(at) = &mut talk.mode else {
            return;
        };
        let modes = talk.access.as_ref().map_or(&[][..], |a| &a.available);
        match code {
            KeyCode::Esc | KeyCode::Char('q') => talk.mode = Mode::Read,
            KeyCode::Char('j') | KeyCode::Down => {
                *at = (*at + 1).min(modes.len().saturating_sub(1));
            }
            KeyCode::Char('k') | KeyCode::Up => *at = at.saturating_sub(1),
            KeyCode::Enter => {
                if let Some(mode) = modes.get(*at).copied() {
                    let thread = talk.thread;
                    talk.mode = Mode::Read;
                    self.order(Order::Allow { thread, mode });
                }
            }
            _ => {}
        }
    }

    fn queue_key(&mut self, code: KeyCode) {
        let Some(talk) = &mut self.talk else { return };
        let (Mode::Queue { at, remove }, Some(queue)) = (&mut talk.mode, &talk.queue) else {
            return;
        };
        let last = queue.messages.len().saturating_sub(1);
        *at = (*at).min(last);
        let message = queue.messages.get(*at);
        let sure = remove.take();
        match (code, message) {
            // The list may have changed since it was asked.
            (KeyCode::Char('y'), _) if let Some(message) = sure => {
                let thread = talk.thread;
                self.order(Order::Remove { thread, message });
            }
            // Any other key says no.
            _ if sure.is_some() => {}
            (KeyCode::Esc | KeyCode::Char('q'), _) => talk.mode = Mode::Read,
            (KeyCode::Char('j') | KeyCode::Down, _) => *at = (*at + 1).min(last),
            (KeyCode::Char('k') | KeyCode::Up, _) => *at = at.saturating_sub(1),
            (KeyCode::Char('d'), Some(message)) => *remove = Some(message.message),
            (KeyCode::Char('e'), Some(message)) => {
                let mut draft = Draft::default();
                draft.insert(&message.text);
                talk.editing = Some((message.clone(), draft));
                talk.mode = Mode::Write;
            }
            (KeyCode::Char('r'), _) if queue.paused => {
                let (thread, version) = (talk.thread, queue.version);
                self.order(Order::Resume { thread, version });
            }
            (KeyCode::Char('r'), _) => self.note = "The queue is not paused".into(),
            _ => {}
        }
    }

    /// Send the draft, or give it to the turn that is going on.
    fn send(&mut self, correction: bool) {
        let Some(talk) = &mut self.talk else { return };
        if self
            .files
            .get(&talk.thread)
            .is_some_and(|files| !files.is_empty())
        {
            if correction {
                self.note = "Corrections cannot include files. Ctrl-O to remove them".into();
            } else if self
                .drafts
                .get(&talk.thread)
                .is_none_or(|d| d.text.trim().is_empty())
            {
                self.note = "Write a message for these files first".into();
            } else {
                talk.panel = Some(Panel::new(Page::Review));
            }
            return;
        }
        self.submit(correction);
    }

    fn submit(&mut self, correction: bool) {
        let Some(talk) = &mut self.talk else { return };
        let draft = self.drafts.entry(talk.thread).or_default();
        if draft.text.trim().is_empty() {
            return;
        }
        let Some(info) = &talk.info else {
            self.note = "Still loading".into();
            return;
        };
        if self.sending.contains_key(&talk.thread) {
            self.note = "Wait until the message before arrives".into();
            return;
        }
        let turn = talk.turn.filter(|_| info.phase != "idle");
        if correction && turn.is_none() {
            self.note = "The agent is not working".into();
            return;
        }
        let binding = if let Some(owner) = info.account.as_ref()
            && (self.account.is_some() || matches!(owner.provider.as_str(), "claude" | "codex"))
        {
            let account = match &talk.native {
                Some(Ok(account))
                    if account.id == owner.id && account.provider == owner.provider =>
                {
                    account
                }
                Some(Err(error)) => {
                    self.note = format!("Account unavailable: {error}");
                    return;
                }
                _ => {
                    self.note = "Loading account capabilities".into();
                    return;
                }
            };
            let Some(backend) = account.backend.as_deref().filter(|_| account.installed) else {
                self.note = "Native chat is unavailable for this account.".into();
                return;
            };
            if info.vendor.as_deref().is_some_and(|v| v != backend) {
                self.note =
                    "This thread uses another transport. Use F9 to review a transfer.".into();
                return;
            }
            Some(native::Binding {
                account: account.clone(),
                workspace: self.workspace.clone(),
            })
        } else {
            None
        };
        if info.vendor.is_none() && talk.vendor.is_none() {
            self.choose_vendor();
            if self.talk.as_ref().is_none_or(|t| t.vendor.is_none()) {
                return;
            }
        }
        let Some(talk) = &mut self.talk else { return };
        let vendor = talk.info.as_ref().and_then(|i| i.vendor.clone());
        let text = std::mem::take(self.drafts.entry(talk.thread).or_default()).text;
        let files = self.files.remove(&talk.thread).unwrap_or_default();
        let id = match self.unsure.remove(&talk.thread) {
            Some(old) if old.text == text && old.correction == correction && old.files == files => {
                old.id
            }
            _ => Uuid::now_v7(),
        };
        self.sending.insert(talk.thread, text.clone());
        talk.spot = None;
        let thread = talk.thread;
        let order = match turn.filter(|_| correction) {
            Some(turn) => Order::Steer {
                binding,
                thread,
                turn,
                id,
                text,
            },
            None => Order::Send {
                binding,
                thread,
                id,
                vendor: vendor.or(talk.vendor.clone()),
                text,
                files,
            },
        };
        self.order(order);
    }

    fn stop(&mut self) {
        let Some(talk) = &self.talk else { return };
        // The loading hint disappears when the turn arrives. Never defer an
        // interrupt to a turn that wasn't visible when Ctrl-C was pressed.
        if talk.loading_turn() {
            return;
        }
        let working = talk.info.as_ref().is_some_and(|i| i.phase != "idle");
        match talk.turn.filter(|_| working) {
            Some(turn) => {
                let thread = talk.thread;
                self.order(Order::Stop { thread, turn });
            }
            None => self.note = "The agent is not working".into(),
        }
    }

    fn answer_key(&mut self, code: KeyCode) {
        let page = self.size.1.max(2) - 1;
        let Some(talk) = &mut self.talk else { return };
        let Mode::Answer {
            request,
            choice,
            top,
        } = &mut talk.mode
        else {
            return;
        };
        let Some(asked) = talk.requests.iter().find(|r| r.request == *request) else {
            return;
        };
        if let Some((_, form)) = talk.form.as_mut().filter(|(id, _)| id == request)
            && !matches!(code, KeyCode::Esc | KeyCode::PageDown | KeyCode::PageUp)
        {
            let answer = match form.key(code) {
                Step::Stay => return,
                Step::Reject => RequestAnswer::Reject,
                Step::Send => match form.content() {
                    Ok(content) => RequestAnswer::Form { content },
                    Err(why) => {
                        self.note = why;
                        return;
                    }
                },
            };
            let order = Order::Answer {
                thread: talk.thread,
                request: *request,
                id: Uuid::now_v7(),
                answer,
            };
            talk.mode = Mode::Read;
            self.order(order);
            return;
        }
        let options = match &asked.ask {
            Ask::Permission { options, .. } => &options[..],
            Ask::Question { .. } => &[],
        };
        match code {
            KeyCode::Esc => talk.mode = Mode::Read,
            // The view stops them at the end.
            KeyCode::Char('j') | KeyCode::Down => *top += 1,
            KeyCode::Char('k') | KeyCode::Up => *top = top.saturating_sub(1),
            KeyCode::PageDown | KeyCode::Char(' ') => *top += page,
            KeyCode::PageUp => *top = top.saturating_sub(page),
            KeyCode::Tab => {
                *choice = Some(match *choice {
                    None if options.is_empty() => Choice::Reject,
                    None | Some(Choice::Reject) if !options.is_empty() => Choice::Option(0),
                    Some(Choice::Option(at)) if at + 1 < options.len() => Choice::Option(at + 1),
                    _ => Choice::Reject,
                });
            }
            KeyCode::Char('x') => *choice = Some(Choice::Reject),
            KeyCode::Char(digit @ '1'..='9') => {
                let at = digit as usize - '1' as usize;
                if at < options.len() {
                    *choice = Some(Choice::Option(at));
                }
            }
            KeyCode::Enter => {
                let answer = match *choice {
                    None => {
                        self.note = "Choose an option first".into();
                        return;
                    }
                    Some(Choice::Option(at)) => RequestAnswer::Option {
                        id: options[at].id.clone(),
                    },
                    Some(Choice::Reject) => RequestAnswer::Reject,
                };
                let order = Order::Answer {
                    thread: talk.thread,
                    request: *request,
                    id: Uuid::now_v7(),
                    answer,
                };
                // Until the daemon says so it could be answered twice, and the
                // second one would only be refused.
                talk.mode = Mode::Read;
                self.order(order);
            }
            _ => {}
        }
    }
}

fn now_ms() -> i64 {
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    since.map_or(0, |d| d.as_millis() as i64)
}

const TRANSFER_TITLE: &str = "Continued from ";

impl Talk {
    fn switch_view(&mut self) {
        self.presentation = match self.presentation {
            Presentation::Terminal => Presentation::Chat,
            Presentation::Chat => Presentation::Terminal,
        };
        std::mem::swap(&mut self.spot, &mut self.other_spot);
        self.columns = 0;
    }

    fn prompt(&self) -> &'static str {
        match self.presentation {
            Presentation::Terminal => "> ",
            Presentation::Chat => "",
        }
    }

    /// The turn of the cursor, or the last one.
    fn focused(&self) -> Option<Uuid> {
        let at = self
            .spot
            .map_or(self.items.len().checked_sub(1), |(item, _)| Some(item));
        at.and_then(|at| self.items.get(at)).map(|item| item.turn)
    }

    /// The usage limit that keeps it stopped, if any.
    fn limit(&self) -> Option<&ThreadLimit> {
        let limit = self.info.as_ref()?.limit.as_ref()?;
        matches!(&*limit.state, "waiting" | "scheduled").then_some(limit)
    }

    fn point(&self, turn: Uuid, edge: &str) -> Option<&TurnCheckpoint> {
        let all = self.checkpoints.as_ref()?.checkpoints.iter();
        all.rev().find(|p| p.turn == turn && p.edge == edge)
    }

    fn loading_turn(&self) -> bool {
        self.info
            .as_ref()
            .is_none_or(|info| info.phase != "idle" && self.turn.is_none())
    }

    fn read(&mut self, cut: bool, events: Vec<ThreadEvent>) {
        self.cut |= cut;
        for ThreadEvent { turn, change, .. } in events {
            self.turn = Some(turn);
            match change {
                ThreadChange::TurnStarted => {}
                ThreadChange::ItemOpened { item, kind, .. } => {
                    self.items.push(Item::new(turn, item, Some(kind)));
                }
                ThreadChange::ItemText { item, text } => {
                    if let Some(item) = self.changing(turn, &item) {
                        item.text += &clean(&text);
                    }
                }
                ThreadChange::ItemOmitted { item, bytes } => {
                    if let Some(item) = self.changing(turn, &item) {
                        item.text += &format!("\n[{bytes} bytes not kept]\n");
                    }
                }
                ThreadChange::ItemClosed { item, ending } => {
                    if let Some(item) = self.changing(turn, &item) {
                        item.ending = Some(ending);
                    }
                }
                ThreadChange::TurnEnded { ending } => {
                    let open = self.items.iter_mut().rev();
                    for item in open.take_while(|i| i.turn == turn) {
                        if item.ending.is_none() {
                            item.ending = Some(ending);
                            item.rows.clear();
                        }
                    }
                    if ending != Ending::Done {
                        let mut mark = Item::new(turn, String::new(), None);
                        mark.ending = Some(ending);
                        self.items.push(mark);
                    }
                }
            }
        }
        self.forget();
    }

    /// An item of the last turn, whose rows are not right any more.
    fn changing(&mut self, turn: Uuid, id: &str) -> Option<&mut Item> {
        let mut last = self.items.iter_mut().rev().take_while(|i| i.turn == turn);
        let item = last.find(|i| i.id == id)?;
        item.rows.clear();
        Some(item)
    }

    /// Drop the oldest text over the limit.
    fn forget(&mut self) {
        let size = |item: &Item| item.text.len() + item.id.len();
        let mut total: usize = self.items.iter().map(size).sum();
        let mut gone = 0;
        while total > KEPT && gone + 1 < self.items.len() {
            total -= size(&self.items[gone]);
            gone += 1;
        }
        if gone > 0 {
            self.items.drain(..gone);
            for spot in [&mut self.spot, &mut self.other_spot] {
                *spot = spot.map(|(item, row)| match item.checked_sub(gone) {
                    Some(item) => (item, row),
                    None => (0, 0),
                });
            }
            self.cut = true;
        }
        if let [only] = &mut self.items[..]
            && only.text.len() > KEPT
        {
            let mut at = only.text.len() - KEPT;
            while !only.text.is_char_boundary(at) {
                at += 1;
            }
            only.text.drain(..at);
            only.rows.clear();
            self.cut = true;
        }
    }

    /// Give every item its rows. Only those that changed have work to do.
    fn lay_out(&mut self, columns: usize) {
        let same = std::mem::replace(&mut self.columns, columns) == columns;
        for item in &mut self.items {
            if item.rows.is_empty() || !same {
                item.rows = view::item(item, columns, self.presentation);
            }
        }
        if let Some((item, row)) = &mut self.spot {
            *item = (*item).min(self.items.len().saturating_sub(1));
            let rows = self.items.get(*item).map_or(0, |i| i.rows.len());
            *row = (*row).min(rows.saturating_sub(1));
        }
    }

    /// Move the cursor by rows. Past the last one it follows the end again.
    fn step(&mut self, by: isize, (columns, _): (usize, usize)) {
        self.lay_out(columns);
        let total: usize = self.items.iter().map(|i| i.rows.len()).sum();
        if total == 0 {
            return;
        }
        let now = match self.spot {
            Some((item, row)) => {
                let before = self.items[..item].iter();
                before.map(|i| i.rows.len()).sum::<usize>() + row
            }
            None => total - 1,
        };
        let mut next = now.saturating_add_signed(by);
        if next >= total {
            self.spot = None;
            return;
        }
        for (at, item) in self.items.iter().enumerate() {
            if next < item.rows.len() {
                self.spot = Some((at, next));
                return;
            }
            next -= item.rows.len();
        }
    }
}

impl Item {
    fn new(turn: Uuid, id: String, kind: Option<ItemKind>) -> Self {
        Self {
            turn,
            id,
            kind,
            text: String::new(),
            ending: None,
            open: false,
            rows: vec![],
        }
    }
}

#[cfg(test)]
mod tests;

fn thread_activity(phase: &str, pending_requests: usize) -> crate::activity::AgentActivity {
    use crate::activity::AgentActivity;
    if pending_requests > 0 {
        return AgentActivity::Waiting;
    }
    match phase.to_ascii_lowercase().as_str() {
        "waiting" | "blocked" | "needs_input" => AgentActivity::Waiting,
        "working" | "running" | "streaming" | "thinking" => AgentActivity::Working,
        "queued" | "pending" => AgentActivity::Queued,
        "error" | "failed" => AgentActivity::Error,
        "done" | "completed" => AgentActivity::Done,
        "settled" => AgentActivity::Settled,
        _ => AgentActivity::Ongoing,
    }
}

fn same_account(a: Option<&ThreadAccount>, b: Option<&ThreadAccount>) -> bool {
    a.zip(b)
        .is_some_and(|(a, b)| a.id == b.id && a.provider == b.provider)
}
