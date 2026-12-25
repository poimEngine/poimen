//! Conversations with an agent (`:chat`). The daemon owns them; this shows
//! what the SDK reads and sends what the user decides.
mod link;
mod text;
mod view;

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind};
use link::{Link, Watch};
use poimen_domain::thread::{ChoiceKind, Ending, ItemKind, ThreadChange, ThreadEvent};
use poimen_protocol::v2::git::GitPath;
use poimen_protocol::v2::threads::{Ask, RequestAnswer, ThreadInfo, ThreadRequest};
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
        workspace: String,
        id: Uuid,
        cwd: GitPath,
    },
    Send {
        thread: Uuid,
        id: Uuid,
        vendor: Option<String>,
        text: String,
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
}
impl Order {
    fn operation(self) -> Operation {
        match self {
            Self::Create { workspace, id, cwd } => Operation::ThreadCreate {
                workspace,
                request_id: id,
                title: String::new(),
                cwd,
            },
            Self::Send {
                thread,
                id,
                vendor,
                text,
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
        }
    }
}

enum Update {
    Threads(Vec<ThreadInfo>),
    Events {
        /// There is more before the first one.
        cut: bool,
        events: Vec<ThreadEvent>,
        info: Box<ThreadInfo>,
        requests: Vec<ThreadRequest>,
    },
    /// Whether the daemon took an order, or the code of its refusal.
    Answer(Order, Result<(), String>),
    Offline(String),
    Online,
    /// The daemon does not let it read.
    Refused(String),
}

/// Where the keyboard goes after a key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum After {
    Stay,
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
}
#[derive(Clone, Copy, Debug, PartialEq)]
enum Choice {
    Option(usize),
    Reject,
}

struct Talk {
    thread: Uuid,
    info: Option<ThreadInfo>,
    items: Vec<Item>,
    /// Text that was not read or not kept.
    cut: bool,
    requests: Vec<ThreadRequest>,
    turn: Option<Uuid>,
    vendor: Option<String>,
    /// The item and the row of the cursor. Without it, always the end.
    spot: Option<(usize, usize)>,
    mode: Mode,
    /// The message that the daemon did not confirm yet.
    sending: Option<String>,
    /// The width of the rows of the items.
    columns: usize,
}

pub(crate) struct Chat {
    link: Link,
    workspace: String,
    cwd: PathBuf,
    /// The agents of the configuration that can talk here.
    vendors: Vec<String>,
    threads: Option<Vec<ThreadInfo>>,
    selected: Option<Uuid>,
    talk: Option<Talk>,
    drafts: BTreeMap<Uuid, Draft>,
    /// The UID of a message that may have arrived, with its text.
    unsure: BTreeMap<Uuid, (Uuid, String)>,
    /// A conversation that is being created.
    creating: Option<Uuid>,
    note: String,
    offline: Option<String>,
    help: bool,
    open: bool,
    /// The columns and rows for the text, from the last time it was drawn.
    size: (usize, usize),
}

impl Chat {
    pub(crate) fn new(socket: &Path) -> Self {
        Self {
            link: Link::new(socket.into()),
            workspace: String::new(),
            cwd: PathBuf::new(),
            vendors: vec![],
            threads: None,
            selected: None,
            talk: None,
            drafts: BTreeMap::new(),
            unsure: BTreeMap::new(),
            creating: None,
            note: String::new(),
            offline: None,
            help: false,
            open: false,
            size: (78, 20),
        }
    }

    /// Show the conversations of a workspace. New ones work in `cwd`.
    pub(crate) fn open(&mut self, workspace: String, cwd: PathBuf, config: &poimen_config::Config) {
        let vendors = config.vendors.iter();
        self.vendors = vendors
            .filter(|(_, v)| v.acp_mode.is_some() && !v.disabled)
            .map(|(name, _)| name.clone())
            .collect();
        self.workspace = workspace;
        self.cwd = cwd;
        self.note.clear();
        self.open = true;
        self.list();
    }

    pub(crate) fn is_open(&self) -> bool {
        self.open
    }

    /// The agents go on, and so do the orders on their way.
    pub(crate) fn close(&mut self) {
        self.open = false;
        self.selected = self.talk.take().map(|t| t.thread).or(self.selected);
        self.link.rest();
    }

    fn list(&mut self) {
        self.selected = self.talk.take().map(|t| t.thread).or(self.selected);
        self.threads = None;
        self.help = false;
        self.link.watch(Watch::Threads(self.workspace.clone()));
    }

    fn enter(&mut self, thread: Uuid, mode: Mode) {
        self.note.clear();
        self.talk = Some(Talk {
            thread,
            info: None,
            items: vec![],
            cut: false,
            requests: vec![],
            turn: None,
            vendor: None,
            spot: None,
            mode,
            sending: None,
            columns: 0,
        });
        self.link.watch(Watch::Thread(thread));
    }

    /// Whether something changed.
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
            Update::Threads(mut all) => {
                // Those that wait for the user first. The others stay in order.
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
            } => {
                if let Some(talk) = &mut self.talk {
                    talk.read(cut, events);
                    if let Mode::Answer { request, .. } = talk.mode
                        && !requests.iter().any(|r| r.request == request)
                    {
                        talk.mode = Mode::Read;
                        self.note = "That request does not wait any more".into();
                    }
                    talk.info = Some(*info);
                    talk.requests = requests;
                }
            }
            Update::Answer(order, result) => self.answered(order, result),
        }
    }

    fn answered(&mut self, order: Order, result: Result<(), String>) {
        match (order, result) {
            (Order::Create { id, .. }, result) => {
                if self.creating.take() != Some(id) || self.talk.is_some() {
                    return;
                }
                match result {
                    Err(why) => self.note = format!("Not created: {why}"),
                    Ok(()) => {
                        self.enter(id, Mode::Write);
                        self.choose_vendor();
                    }
                }
            }
            (
                Order::Send {
                    thread, id, text, ..
                },
                result,
            ) => {
                if let Some(talk) = self.talk.as_mut().filter(|t| t.thread == thread) {
                    talk.sending = None;
                }
                let Err(why) = result else {
                    return;
                };
                // What was written meanwhile goes after it.
                let draft = self.drafts.entry(thread).or_default();
                draft.text.insert_str(0, &text);
                draft.at += text.len();
                self.unsure.insert(thread, (id, text));
                self.note = format!("Not sent: {why}");
            }
            (Order::Answer { .. }, Ok(())) => self.note = "Answered".into(),
            (Order::Answer { .. }, Err(why)) => self.note = format!("Not answered: {why}"),
            (Order::Stop { .. }, Ok(())) => self.note = "The agent was told to stop".into(),
            (Order::Stop { .. }, Err(why)) => self.note = format!("Not stopped: {why}"),
        }
    }

    /// Everything that happens in the terminal while the chat is open.
    pub(crate) fn event(&mut self, event: &Event) -> After {
        match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => return self.key(*key),
            Event::Paste(text) => self.paste(text),
            Event::Mouse(mouse) => match mouse.kind {
                MouseEventKind::ScrollDown => self.scroll(true),
                MouseEventKind::ScrollUp => self.scroll(false),
                _ => {}
            },
            _ => {}
        }
        After::Stay
    }

    /// Text from the clipboard. It never acts as keys.
    fn paste(&mut self, text: &str) {
        match &self.talk {
            Some(talk) if talk.mode == Mode::Write => {
                self.drafts.entry(talk.thread).or_default().insert(text);
            }
            _ => self.note = "Press i before you paste a message".into(),
        }
    }

    fn scroll(&mut self, down: bool) {
        let by = if down { 3 } else { -3 };
        match &mut self.talk {
            Some(talk) => talk.step(by, self.size),
            None => self.select(by.signum()),
        }
    }

    fn key(&mut self, key: KeyEvent) -> After {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        if control && matches!(key.code, KeyCode::Char('\\' | '4')) {
            return After::Navigation;
        }
        if self.help {
            self.help = false;
            return After::Stay;
        }
        self.note.clear();
        let Some(talk) = &mut self.talk else {
            return self.list_key(key.code, control);
        };
        if control && key.code == KeyCode::Char('c') {
            self.stop();
            return After::Stay;
        }
        match talk.mode {
            Mode::Write => self.write_key(key.code, key.modifiers),
            Mode::Vendor(_) => self.vendor_key(key.code),
            Mode::Answer { .. } => self.answer_key(key.code),
            Mode::Read if !control => self.read_key(key.code),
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
        if self.vendors.is_empty() {
            self.note = "No agent can talk here: set acp_mode in a vendor of config.toml".into();
            return;
        }
        let id = Uuid::now_v7();
        self.creating = Some(id);
        self.note = "Creating".into();
        self.order(Order::Create {
            workspace: self.workspace.clone(),
            id,
            cwd: GitPath::new(self.cwd.as_os_str().as_bytes()),
        });
    }

    /// The only one there is, or let the user pick.
    fn choose_vendor(&mut self) {
        if let Some(talk) = &mut self.talk {
            match &self.vendors[..] {
                [] => self.note = "No agent: set acp_mode in a vendor of config.toml".into(),
                [one] => talk.vendor = Some(one.clone()),
                _ => talk.mode = Mode::Vendor(0),
            }
        }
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
            }
            KeyCode::Esc => talk.mode = Mode::Read,
            _ => {}
        }
    }

    fn read_key(&mut self, code: KeyCode) {
        let size = self.size;
        let Some(talk) = &mut self.talk else { return };
        let page = size.1.max(2) as isize - 1;
        match code {
            KeyCode::Esc | KeyCode::Char('q') => self.list(),
            KeyCode::Char('?') => self.help = true,
            KeyCode::Char('i') => talk.mode = Mode::Write,
            KeyCode::Char('a') => match talk.requests.first() {
                Some(first) => {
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
    }

    fn write_key(&mut self, code: KeyCode, modifiers: KeyModifiers) {
        let Some(talk) = &mut self.talk else { return };
        let draft = self.drafts.entry(talk.thread).or_default();
        let most = self.size.0;
        let control = modifiers.contains(KeyModifiers::CONTROL);
        let alt = modifiers.contains(KeyModifiers::ALT);
        match code {
            KeyCode::Esc => talk.mode = Mode::Read,
            KeyCode::Enter if alt || modifiers.contains(KeyModifiers::SHIFT) => draft.insert("\n"),
            KeyCode::Char('j') if control => draft.insert("\n"),
            KeyCode::Enter => self.send(),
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

    fn send(&mut self) {
        let Some(talk) = &mut self.talk else { return };
        let draft = self.drafts.entry(talk.thread).or_default();
        if draft.text.trim().is_empty() {
            return;
        }
        let Some(info) = &talk.info else {
            self.note = "Still loading".into();
            return;
        };
        if talk.sending.is_some() {
            self.note = "Wait until the message before arrives".into();
            return;
        }
        if info.vendor.is_none() && talk.vendor.is_none() {
            self.choose_vendor();
            if self.talk.as_ref().is_none_or(|t| t.vendor.is_none()) {
                return;
            }
        }
        let Some(talk) = &mut self.talk else { return };
        let vendor = talk.info.as_ref().and_then(|i| i.vendor.clone());
        let text = std::mem::take(self.drafts.entry(talk.thread).or_default()).text;
        // The same text again is the same message, if it arrived after all.
        let id = match self.unsure.remove(&talk.thread) {
            Some((id, before)) if before == text => id,
            _ => Uuid::now_v7(),
        };
        talk.sending = Some(text.clone());
        talk.spot = None;
        let order = Order::Send {
            thread: talk.thread,
            id,
            vendor: vendor.or(talk.vendor.clone()),
            text,
        };
        self.order(order);
    }

    fn stop(&mut self) {
        let Some(talk) = &self.talk else { return };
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

impl Talk {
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
            self.spot = self.spot.map(|(item, row)| match item.checked_sub(gone) {
                Some(item) => (item, row),
                None => (0, 0),
            });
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
                item.rows = view::item(item, columns);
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
