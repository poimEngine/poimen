//! `:fanout`: the fan-outs of the workspace, the comparison of one, and the
//! form that starts a new one. The daemon owns every rule; the backend turns
//! each [`FanoutEffect`] into a call and brings its answer back with
//! [`FanoutStudio::apply`].

use super::calls::FanoutUpdate;
use super::lines;
use crate::chat::text::{fit, line};
use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use poimen_config::accounts::{accounts_file, chat_provider, load_accounts};
use poimen_protocol::v2::Uuid;
use poimen_protocol::v2::fanout::{AttemptSpec, DiscardItem, FanoutInfo, FanoutState, short_id};
use poimen_protocol::v2::pulls::PullDraft;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use std::cell::Cell;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

/// Each ask's id, across studios: an answer to one closed with its view must
/// not be taken for another's. 0 is the start form's.
static ASKS: AtomicU64 = AtomicU64::new(1);

/// What the new-fan-out form sends. The check command runs as `sh -c`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FanoutStartForm {
    pub task: String,
    pub attempts: Vec<AttemptSpec>,
    pub checks: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FanoutEffect {
    Stay,
    Close,
    /// Open this thread in `:chat`.
    OpenChat(Uuid),
    /// Show the changes of this attempt.
    ShowDiff(u8),
    PreviewPick(u8),
    ConfirmPick(String),
    /// No attempts means every one that was not picked.
    PreviewDiscard(Vec<u8>),
    ConfirmDiscard(String),
    Cancel,
    Refresh,
    Start(FanoutStartForm),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Screen {
    List,
    Compare,
    Form,
}

/// A pick or discard waiting for `y`. Its text and token arrive later, with
/// its `id`.
struct Ask {
    id: u64,
    pick: bool,
    attempts: Vec<u8>,
    text: Vec<String>,
    token: String,
    top: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Field {
    Task,
    Attempt(usize),
    Checks,
    Start,
}

struct Row {
    vendor: usize,
    account: Option<String>,
    role: Option<String>,
}

const MAX_ATTEMPTS: usize = 8;
const MIN_ATTEMPTS: usize = 2;

pub struct FanoutStudio {
    fanouts: Vec<FanoutInfo>,
    shown: Option<Uuid>,
    screen: Screen,
    selected: usize,
    attempt: usize,
    ask: Option<Ask>,
    help: bool,
    pub notice: String,
    /// What runs, and the ask it confirmed: only that ask's answer ends it.
    busy: Option<(u64, &'static str)>,
    task: String,
    rows: Vec<Row>,
    checks: String,
    field: Field,
    /// Agents with a structured adapter, as `:chat` offers them.
    vendors: Vec<String>,
    /// `(provider, alias)` of each active registered account.
    accounts: Vec<(String, String)>,
    roles: Vec<String>,
    last_body_area: Cell<Rect>,
    last_skip: Cell<usize>,
}

impl FanoutStudio {
    pub fn new(vendors: Vec<String>, accounts: Vec<(String, String)>, roles: Vec<String>) -> Self {
        let rows = (0..MIN_ATTEMPTS)
            .map(|i| Row {
                vendor: i % vendors.len().max(1),
                account: None,
                role: None,
            })
            .collect();
        Self {
            fanouts: Vec::new(),
            shown: None,
            screen: Screen::List,
            selected: 0,
            attempt: 0,
            ask: None,
            help: false,
            notice: String::new(),
            busy: None,
            task: String::new(),
            rows,
            checks: String::new(),
            field: Field::Task,
            vendors,
            accounts,
            roles,
            last_body_area: Cell::new(Rect::default()),
            last_skip: Cell::new(0),
        }
    }

    /// With the vendors, accounts and roles of this configuration.
    pub fn open(root: &Path, config: &poimen_config::Config) -> Self {
        let vendors = config
            .vendors
            .iter()
            .filter(|(_, v)| v.acp_mode.is_some() && v.available())
            .map(|(name, _)| name.clone())
            .collect();
        let accounts = load_accounts(&accounts_file(root))
            .unwrap_or_default()
            .into_iter()
            .filter(|a| a.active())
            .map(|a| (a.provider, a.alias))
            .collect();
        Self::new(vendors, accounts, config.roles.keys().cloned().collect())
    }

    /// The fan-out being compared.
    pub fn shown(&self) -> Option<&FanoutInfo> {
        let id = self.shown?;
        self.fanouts.iter().find(|f| f.fanout == id)
    }

    /// The attempts of the pick or discard waiting for confirmation.
    pub fn asked(&self) -> Option<&[u8]> {
        self.ask.as_ref().map(|a| a.attempts.as_slice())
    }

    /// The id the answers to the open ask carry.
    pub fn ask_id(&self) -> u64 {
        self.ask.as_ref().map_or(0, |a| a.id)
    }

    /// The open ask, if `id` is its and it is a pick (or a discard).
    fn waiting(&mut self, id: u64, pick: bool) -> Option<&mut Ask> {
        self.ask.as_mut().filter(|a| a.id == id && a.pick == pick)
    }

    /// The answer to ask `id` arrived: what waited on it stops waiting.
    fn ended(&mut self, id: u64) -> bool {
        let busy = self.busy.is_some_and(|(b, _)| b == id);
        let open = self.ask.as_ref().is_some_and(|a| a.id == id);
        if busy {
            self.busy = None;
        }
        if open {
            self.ask = None;
        }
        busy || open
    }

    fn upsert(&mut self, info: FanoutInfo) {
        match self.fanouts.iter_mut().find(|f| f.fanout == info.fanout) {
            Some(old) => *old = info,
            None => self.fanouts.insert(0, info),
        }
    }

    pub fn apply(&mut self, update: FanoutUpdate) {
        match update {
            FanoutUpdate::Listed(Ok(all)) => {
                self.fanouts = all;
                self.selected = self.selected.min(self.fanouts.len().saturating_sub(1));
            }
            FanoutUpdate::Info(Ok(info)) => self.upsert(info),
            FanoutUpdate::Listed(Err(e))
            | FanoutUpdate::Info(Err(e))
            | FanoutUpdate::Done(Err(e)) => self.notice = e,
            FanoutUpdate::Done(Ok(info)) => {
                self.notice.clear();
                self.upsert(info);
            }
            FanoutUpdate::Started(result) => {
                self.ended(0);
                match result {
                    Ok(info) => {
                        self.notice = format!("Started fan-out {}.", short_id(info.fanout));
                        self.show(info);
                    }
                    Err(e) => self.notice = e,
                }
            }
            FanoutUpdate::PickPreview(id, Ok((draft, token))) => {
                if let Some(ask) = self.waiting(id, true) {
                    ask.text = draft_lines(&draft);
                    ask.token = token;
                }
            }
            FanoutUpdate::DiscardPreview(id, Ok((items, token))) => {
                let Some(ask) = self.waiting(id, false) else {
                    return;
                };
                if items.is_empty() {
                    self.ask = None;
                    self.notice = "Nothing to discard.".into();
                } else {
                    ask.text = discard_lines(&items);
                    ask.token = token;
                }
            }
            FanoutUpdate::PickPreview(id, Err(e)) | FanoutUpdate::DiscardPreview(id, Err(e)) => {
                if self.ask.as_ref().is_some_and(|a| a.id == id) {
                    self.ask = None;
                    self.notice = e;
                }
            }
            // Said even when its ask is gone: it is the end of a publication.
            FanoutUpdate::Picked(id, result) => {
                self.ended(id);
                match result {
                    Ok((info, url)) => {
                        self.notice = format!("Published {url}");
                        self.upsert(info);
                    }
                    Err(e) => self.notice = e,
                }
            }
            FanoutUpdate::Discarded(id, result) => {
                let mine = self.ended(id);
                match result {
                    Ok(info) => {
                        if mine {
                            self.notice.clear();
                        }
                        self.upsert(info);
                    }
                    Err(e) => self.notice = e,
                }
            }
        }
    }

    /// Compare `info`.
    pub fn show(&mut self, info: FanoutInfo) {
        self.shown = Some(info.fanout);
        self.upsert(info);
        self.screen = Screen::Compare;
        self.attempt = 0;
    }

    pub fn handle_event(&mut self, event: &Event) -> FanoutEffect {
        match event {
            Event::Key(key) => self.handle_key(*key),
            Event::Mouse(mouse) => self.handle_mouse(*mouse),
            Event::Paste(text) if self.screen == Screen::Form => {
                match self.field {
                    Field::Task => self.task.push_str(text),
                    Field::Checks => self.checks.push_str(&line(text)),
                    _ => {}
                }
                FanoutEffect::Stay
            }
            _ => FanoutEffect::Stay,
        }
    }

    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> FanoutEffect {
        if self.help {
            if mouse.kind == MouseEventKind::Down(MouseButton::Left) {
                self.help = false;
            }
            return FanoutEffect::Stay;
        }
        if let Some(ask) = self.ask.as_mut() {
            match mouse.kind {
                MouseEventKind::ScrollDown => {
                    ask.top = (ask.top + 1).min(ask.text.len().saturating_sub(1));
                }
                MouseEventKind::ScrollUp => {
                    ask.top = ask.top.saturating_sub(1);
                }
                _ => {}
            }
            return FanoutEffect::Stay;
        }
        match mouse.kind {
            MouseEventKind::ScrollDown => match self.screen {
                Screen::List => {
                    self.selected = (self.selected + 1).min(self.fanouts.len().saturating_sub(1));
                }
                Screen::Compare => {
                    let count = self.shown().map_or(0, |f| f.attempts.len());
                    self.attempt = (self.attempt + 1).min(count.saturating_sub(1));
                }
                Screen::Form => {
                    self.field = match self.field {
                        Field::Task => Field::Attempt(0),
                        Field::Attempt(i) if i + 1 < self.rows.len() => Field::Attempt(i + 1),
                        Field::Attempt(_) => Field::Checks,
                        Field::Checks => Field::Start,
                        Field::Start => Field::Start,
                    };
                }
            },
            MouseEventKind::ScrollUp => match self.screen {
                Screen::List => {
                    self.selected = self.selected.saturating_sub(1);
                }
                Screen::Compare => {
                    self.attempt = self.attempt.saturating_sub(1);
                }
                Screen::Form => {
                    self.field = match self.field {
                        Field::Task => Field::Task,
                        Field::Attempt(0) => Field::Task,
                        Field::Attempt(i) => Field::Attempt(i - 1),
                        Field::Checks => Field::Attempt(self.rows.len().saturating_sub(1)),
                        Field::Start => Field::Checks,
                    };
                }
            },
            MouseEventKind::Down(MouseButton::Left) => {
                let body = self.last_body_area.get();
                if body.width > 0
                    && body.height > 0
                    && mouse.column >= body.x
                    && mouse.column < body.x.saturating_add(body.width)
                    && mouse.row >= body.y
                    && mouse.row < body.y.saturating_add(body.height)
                {
                    let line_idx = self.last_skip.get() + (mouse.row - body.y) as usize;
                    match self.screen {
                        Screen::List => {
                            // Row 0 is the column header (`id state n task`).
                            if line_idx >= 1 {
                                let idx = line_idx - 1;
                                if idx < self.fanouts.len() {
                                    if self.selected == idx {
                                        let info = self.fanouts[idx].clone();
                                        self.show(info);
                                        return FanoutEffect::Refresh;
                                    }
                                    self.selected = idx;
                                }
                            }
                        }
                        Screen::Compare => {
                            // Rows 0..2 are task summary and table header; attempt rows start at 2.
                            if line_idx >= 2 {
                                let idx = line_idx - 2;
                                if let Some(info) = self.shown()
                                    && idx < info.attempts.len()
                                {
                                    if self.attempt == idx {
                                        let attempt = &info.attempts[idx];
                                        return match attempt.thread {
                                            Some(thread) => FanoutEffect::OpenChat(thread),
                                            None => self.say(format!(
                                                "Attempt {} has no thread yet.",
                                                attempt.index
                                            )),
                                        };
                                    }
                                    self.attempt = idx;
                                }
                            }
                        }
                        Screen::Form => {
                            let n = self.rows.len();
                            if line_idx == 0 {
                                self.field = Field::Task;
                            } else if line_idx >= 2 && line_idx < 2 + n {
                                self.field = Field::Attempt(line_idx - 2);
                            } else if line_idx == 2 + n {
                                self.field = Field::Checks;
                            } else if line_idx == 3 + n {
                                self.field = Field::Start;
                                return self.submit();
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        FanoutEffect::Stay
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> FanoutEffect {
        if key.kind == KeyEventKind::Release {
            return FanoutEffect::Stay;
        }
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        // `Ctrl+\` is the escape hatch everywhere; some terminals send `Ctrl+4`.
        if control && matches!(key.code, KeyCode::Char('c' | '\\' | '4')) {
            return FanoutEffect::Close;
        }
        if self.help {
            if matches!(key.code, KeyCode::Esc | KeyCode::Char('?' | 'q')) {
                self.help = false;
            }
            return FanoutEffect::Stay;
        }
        if self.ask.is_some() {
            return self.ask_key(key.code);
        }
        match self.screen {
            Screen::Form => self.form_key(key.code, control),
            Screen::List => self.list_key(key.code),
            Screen::Compare => self.compare_key(key.code),
        }
    }

    fn ask_key(&mut self, code: KeyCode) -> FanoutEffect {
        let Some(ask) = self.ask.as_mut() else {
            return FanoutEffect::Stay;
        };
        match code {
            KeyCode::Char('y') if !ask.token.is_empty() && self.busy.is_none() => {
                self.busy = Some((
                    ask.id,
                    match ask.pick {
                        true => "Publishing... (it can take minutes; the daemon goes on)",
                        false => "Discarding...",
                    },
                ));
                match ask.pick {
                    true => FanoutEffect::ConfirmPick(ask.token.clone()),
                    false => FanoutEffect::ConfirmDiscard(ask.token.clone()),
                }
            }
            KeyCode::Char('n' | 'q') | KeyCode::Esc => {
                self.ask = None;
                FanoutEffect::Stay
            }
            KeyCode::Down | KeyCode::Char('j') => {
                ask.top = (ask.top + 1).min(ask.text.len().saturating_sub(1));
                FanoutEffect::Stay
            }
            KeyCode::Up | KeyCode::Char('k') => {
                ask.top = ask.top.saturating_sub(1);
                FanoutEffect::Stay
            }
            _ => FanoutEffect::Stay,
        }
    }

    fn list_key(&mut self, code: KeyCode) -> FanoutEffect {
        match code {
            KeyCode::Esc | KeyCode::Char('q') => FanoutEffect::Close,
            KeyCode::Down | KeyCode::Char('j') => {
                self.selected = (self.selected + 1).min(self.fanouts.len().saturating_sub(1));
                FanoutEffect::Stay
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.selected = self.selected.saturating_sub(1);
                FanoutEffect::Stay
            }
            KeyCode::Enter => match self.fanouts.get(self.selected) {
                Some(info) => {
                    self.show(info.clone());
                    FanoutEffect::Refresh
                }
                None => FanoutEffect::Stay,
            },
            KeyCode::Char('N') => self.new_form(),
            KeyCode::Char('r') => FanoutEffect::Refresh,
            KeyCode::Char('?') => {
                self.help = true;
                FanoutEffect::Stay
            }
            _ => FanoutEffect::Stay,
        }
    }

    fn new_form(&mut self) -> FanoutEffect {
        self.screen = Screen::Form;
        self.field = Field::Task;
        self.notice.clear();
        FanoutEffect::Stay
    }

    fn compare_key(&mut self, code: KeyCode) -> FanoutEffect {
        let Some(info) = self.shown() else {
            self.screen = Screen::List;
            return FanoutEffect::Refresh;
        };
        let count = info.attempts.len();
        let attempt = info.attempts.get(self.attempt);
        let index = attempt.map(|a| a.index);
        let thread = attempt.and_then(|a| a.thread);
        let worktree = attempt.is_some_and(|a| a.worktree.is_some());
        match code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.screen = Screen::List;
                self.shown = None;
                FanoutEffect::Refresh
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.attempt = (self.attempt + 1).min(count.saturating_sub(1));
                FanoutEffect::Stay
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.attempt = self.attempt.saturating_sub(1);
                FanoutEffect::Stay
            }
            KeyCode::Enter => match (thread, index) {
                (Some(thread), _) => FanoutEffect::OpenChat(thread),
                (None, Some(n)) => self.say(format!("Attempt {n} has no thread yet.")),
                _ => FanoutEffect::Stay,
            },
            KeyCode::Char('d') => match index {
                Some(n) if worktree => FanoutEffect::ShowDiff(n),
                Some(n) => self.say(format!("Attempt {n} has no worktree.")),
                None => FanoutEffect::Stay,
            },
            KeyCode::Char('p') => match index {
                Some(n) if self.busy.is_none() => {
                    self.asking(true, vec![n], "Preparing the pull request...");
                    FanoutEffect::PreviewPick(n)
                }
                _ => FanoutEffect::Stay,
            },
            // `x` the selected attempt, `X` every one not picked.
            KeyCode::Char(key @ ('x' | 'X')) if self.busy.is_none() => {
                let attempts = match (key, index) {
                    ('x', Some(n)) => vec![n],
                    ('x', None) => return FanoutEffect::Stay,
                    _ => vec![],
                };
                self.asking(false, attempts.clone(), "Listing what would be removed...");
                FanoutEffect::PreviewDiscard(attempts)
            }
            KeyCode::Char('c') => FanoutEffect::Cancel,
            KeyCode::Char('r') => FanoutEffect::Refresh,
            KeyCode::Char('N') => self.new_form(),
            KeyCode::Char('?') => {
                self.help = true;
                FanoutEffect::Stay
            }
            _ => FanoutEffect::Stay,
        }
    }

    fn say(&mut self, notice: String) -> FanoutEffect {
        self.notice = notice;
        FanoutEffect::Stay
    }

    fn asking(&mut self, pick: bool, attempts: Vec<u8>, wait: &str) {
        self.notice.clear();
        self.ask = Some(Ask {
            id: ASKS.fetch_add(1, Ordering::Relaxed),
            pick,
            attempts,
            text: vec![wait.into()],
            token: String::new(),
            top: 0,
        });
    }

    fn fields(&self) -> Vec<Field> {
        let mut all = vec![Field::Task];
        all.extend((0..self.rows.len()).map(Field::Attempt));
        all.extend([Field::Checks, Field::Start]);
        all
    }

    fn move_field(&mut self, by: isize) {
        let all = self.fields();
        let at = all.iter().position(|f| *f == self.field).unwrap_or(0);
        let next = (at as isize + by).rem_euclid(all.len() as isize) as usize;
        self.field = all[next];
    }

    fn form_key(&mut self, code: KeyCode, control: bool) -> FanoutEffect {
        match code {
            KeyCode::Esc => {
                self.screen = match self.shown {
                    Some(_) => Screen::Compare,
                    None => Screen::List,
                };
                return FanoutEffect::Stay;
            }
            KeyCode::Char('s') if control => return self.submit(),
            KeyCode::Tab | KeyCode::Down => self.move_field(1),
            KeyCode::BackTab | KeyCode::Up => self.move_field(-1),
            KeyCode::Enter if self.field == Field::Start => return self.submit(),
            KeyCode::Enter => self.move_field(1),
            _ => {}
        }
        if control {
            return FanoutEffect::Stay;
        }
        let text = match self.field {
            Field::Task => Some(&mut self.task),
            Field::Checks => Some(&mut self.checks),
            _ => None,
        };
        if let Some(text) = text {
            match code {
                KeyCode::Char(c) => text.push(c),
                KeyCode::Backspace => {
                    text.pop();
                }
                _ => {}
            }
            return FanoutEffect::Stay;
        }
        if code == KeyCode::Char('?') {
            self.help = true;
        }
        let Field::Attempt(i) = self.field else {
            return FanoutEffect::Stay;
        };
        let vendors = self.vendors.len().max(1);
        match code {
            KeyCode::Left | KeyCode::Right => {
                let row = &mut self.rows[i];
                row.vendor = match code {
                    KeyCode::Left => (row.vendor + vendors - 1) % vendors,
                    _ => (row.vendor + 1) % vendors,
                };
                row.account = None;
            }
            KeyCode::Char('a') => {
                let provider = self.vendor(i).map(|v| chat_provider(v).to_owned());
                let options: Vec<String> = self
                    .accounts
                    .iter()
                    .filter(|(p, _)| Some(p) == provider.as_ref())
                    .map(|(_, alias)| alias.clone())
                    .collect();
                self.rows[i].account = cycle(&options, &self.rows[i].account);
            }
            KeyCode::Char('o') => {
                self.rows[i].role = cycle(&self.roles, &self.rows[i].role);
            }
            KeyCode::Char('+') if self.rows.len() < MAX_ATTEMPTS => {
                let vendor = (self.rows[i].vendor + 1) % vendors;
                self.rows.insert(
                    i + 1,
                    Row {
                        vendor,
                        account: None,
                        role: None,
                    },
                );
                self.field = Field::Attempt(i + 1);
            }
            KeyCode::Char('-') | KeyCode::Delete if self.rows.len() > MIN_ATTEMPTS => {
                self.rows.remove(i);
                self.field = Field::Attempt(i.min(self.rows.len() - 1));
            }
            _ => {}
        }
        FanoutEffect::Stay
    }

    fn vendor(&self, row: usize) -> Option<&String> {
        self.vendors.get(self.rows[row].vendor)
    }

    fn submit(&mut self) -> FanoutEffect {
        if self.busy.is_some() {
            return FanoutEffect::Stay;
        }
        if self.vendors.is_empty() {
            return self.say("No agent with a structured adapter is configured.".into());
        }
        if self.task.trim().is_empty() {
            self.field = Field::Task;
            return self.say("Write the task first.".into());
        }
        let attempts = (0..self.rows.len())
            .map(|i| AttemptSpec {
                vendor: self.vendor(i).cloned().unwrap_or_default(),
                account: self.rows[i].account.clone(),
                role: self.rows[i].role.clone(),
                mode: None,
            })
            .collect();
        let checks = self.checks.trim();
        self.busy = Some((0, "Starting..."));
        self.notice.clear();
        FanoutEffect::Start(FanoutStartForm {
            task: self.task.clone(),
            attempts,
            checks: (!checks.is_empty()).then(|| checks.to_owned()),
        })
    }

    pub fn render(&self, frame: &mut Frame<'_>, area: Rect, ascii: bool) {
        frame.render_widget(Clear, area);
        let title = match (self.screen, self.shown) {
            (Screen::Compare, Some(id)) => format!(" Fan-out {} ", short_id(id)),
            (Screen::Form, _) => " New fan-out ".into(),
            _ => format!(" Fan-outs ({}) ", self.fanouts.len()),
        };
        let mut block = Block::default().borders(Borders::ALL).title(title);
        if ascii {
            block = block.border_set(super::ASCII_BORDER);
        }
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let width = usize::from(inner.width);
        let plain = |text: &str| fit(&clean(text, ascii), width);
        let (mut body, selected, hints) = self.body(inner.width, ascii);
        let status = self.busy.map_or(self.notice.clone(), |(_, b)| b.to_owned());
        let room = usize::from(inner.height).saturating_sub(2);
        // Keep the selected row on the screen.
        let skip = selected.map_or(0, |s| (s + 1).saturating_sub(room));
        self.last_body_area
            .set(Rect::new(inner.x, inner.y, inner.width, room as u16));
        self.last_skip.set(skip);
        let reversed = Style::default().add_modifier(Modifier::REVERSED);
        let mut out: Vec<Line> = body
            .drain(..)
            .enumerate()
            .skip(skip)
            .take(room)
            .map(|(i, text)| match Some(i) == selected {
                true => Line::styled(plain(&text), reversed),
                false => Line::raw(plain(&text)),
            })
            .collect();
        out.resize(room, Line::raw(""));
        out.push(Line::styled(
            plain(&status),
            Style::default().add_modifier(Modifier::BOLD),
        ));
        out.push(Line::raw(plain(hints)));
        frame.render_widget(Paragraph::new(out), inner);
    }

    /// The lines, the one to highlight and the key hints.
    fn body(&self, width: u16, ascii: bool) -> (Vec<String>, Option<usize>, &'static str) {
        if self.help {
            return (help(self.screen), None, "? or Esc close help");
        }
        if let Some(ask) = &self.ask {
            let hints = match ask.pick {
                true => "y publish  n/Esc cancel  j/k scroll",
                false => "y discard  n/Esc cancel  j/k scroll",
            };
            return (
                ask.text[ask.top.min(ask.text.len())..].to_vec(),
                None,
                hints,
            );
        }
        match self.screen {
            Screen::List => {
                if self.fanouts.is_empty() {
                    let none = "No fan-outs in this workspace. N starts one.";
                    return (
                        vec![none.into()],
                        None,
                        "N new  r refresh  ? help  Esc close",
                    );
                }
                let mut out = vec!["   id        state      n  task".to_owned()];
                for (i, f) in self.fanouts.iter().enumerate() {
                    let mark = if i == self.selected { ">" } else { " " };
                    out.push(format!(
                        "{mark}  {}  {:<9} {:>2}  {}",
                        short_id(f.fanout),
                        state(f.state),
                        f.attempts.len(),
                        line(f.task.lines().next().unwrap_or_default())
                    ));
                }
                let hints = "Enter compare  N new  r refresh  ? help  Esc close";
                (out, Some(self.selected + 1), hints)
            }
            Screen::Compare => {
                let hints =
                    "Enter open in :chat  d diff  p pick  x discard  c cancel  r refresh  ? help";
                let Some(info) = self.shown() else {
                    return (vec![], None, hints);
                };
                let mut out = lines(info, width, ascii);
                if let Some(winner) = info.winner {
                    out.push(format!("Picked attempt {winner}"));
                }
                if let Some(url) = &info.pull_request {
                    out.push(format!("Pull request {url}"));
                }
                (out, Some(self.attempt + 2), hints)
            }
            Screen::Form => (self.form_lines(), None, self.form_hints()),
        }
    }

    fn form_lines(&self) -> Vec<String> {
        let mark = |f: Field| if self.field == f { ">" } else { " " };
        let cursor = |f: Field| if self.field == f { "_" } else { "" };
        let mut out = Vec::new();
        let task: Vec<&str> = self.task.lines().collect();
        let first = task.first().copied().unwrap_or_default();
        let more = match task.len() {
            0 | 1 => String::new(),
            n => format!("  (+{} lines)", n - 1),
        };
        out.push(format!(
            "{} Task: {first}{}{more}",
            mark(Field::Task),
            cursor(Field::Task)
        ));
        out.push(format!("  Attempts ({MIN_ATTEMPTS}-{MAX_ATTEMPTS}):"));
        for (i, row) in self.rows.iter().enumerate() {
            let vendor = self.vendor(i).map_or("(no agent)", String::as_str);
            out.push(format!(
                "{} {}  {vendor:<16} account {:<12} role {}",
                mark(Field::Attempt(i)),
                i + 1,
                row.account.as_deref().unwrap_or("-"),
                row.role.as_deref().unwrap_or("-"),
            ));
        }
        out.push(format!(
            "{} Checks (sh -c, optional): {}{}",
            mark(Field::Checks),
            self.checks,
            cursor(Field::Checks)
        ));
        out.push(format!("{} [ Start ]", mark(Field::Start)));
        out
    }

    fn form_hints(&self) -> &'static str {
        match self.field {
            Field::Attempt(_) => {
                "<-/-> agent  a account  o role  + add  - remove  Tab next  Esc back"
            }
            _ => "Tab next field  Ctrl+S start  Esc back",
        }
    }
}

/// `None`, then each option in turn.
fn cycle(options: &[String], current: &Option<String>) -> Option<String> {
    let next = match current {
        None => 0,
        Some(now) => options.iter().position(|o| o == now).map_or(0, |at| at + 1),
    };
    options.get(next).cloned()
}

fn clean(text: &str, ascii: bool) -> String {
    let text = line(text);
    match ascii {
        true => text.replace(|c: char| !c.is_ascii(), "?"),
        false => text,
    }
}

fn state(state: FanoutState) -> &'static str {
    match state {
        FanoutState::Running => "running",
        FanoutState::Done => "done",
        FanoutState::Picked => "picked",
        FanoutState::Cancelled => "cancelled",
        FanoutState::Discarded => "discarded",
    }
}

fn draft_lines(draft: &PullDraft) -> Vec<String> {
    let mut out = vec![
        "Pull request draft. Nothing is published until you press y.".to_owned(),
        format!("Title        {}", draft.title),
        format!("Branch       {} -> {}", draft.branch, draft.base),
        format!("Repository   {}/{}", draft.host, draft.repository),
    ];
    if let Some(open) = &draft.existing {
        out.push(format!("Already open {}", open.url));
    }
    if draft.uncommitted {
        out.push("The uncommitted changes of the attempt will be committed and included.".into());
    }
    out.push("Description".into());
    out.extend(draft.description.lines().map(|l| format!("  {l}")));
    out
}

fn discard_lines(items: &[DiscardItem]) -> Vec<String> {
    let mut out = vec![
        "This removes these worktrees and branches. The threads stay in history,".to_owned(),
        "and a picked attempt keeps its branch.".into(),
    ];
    for item in items {
        let flags: Vec<_> = [
            (item.missing, "missing"),
            (item.dirty, "uncommitted changes"),
            (item.unmerged, "unmerged commits"),
        ]
        .iter()
        .filter_map(|(on, t)| on.then_some(*t))
        .collect();
        let mut row = format!("  {}  {}  {}", item.index, item.branch, item.worktree);
        if !flags.is_empty() {
            row += &format!("  [{}]", flags.join(", "));
        }
        out.push(row);
    }
    out
}

fn help(screen: Screen) -> Vec<String> {
    let lines: &[&str] = match screen {
        Screen::List => &[
            "Fan-outs",
            "  j/k      move               Enter  compare the attempts",
            "  N        new fan-out        r      refresh",
            "  Esc      close              Ctrl+\\ close from anywhere",
        ],
        Screen::Compare => &[
            "Fan-out comparison",
            "  j/k      move               Enter  open the attempt in :chat",
            "  d        its changes        r      refresh",
            "  p        pick: preview the pull request, then y publishes it",
            "  x        discard this attempt: preview, then y",
            "  X        discard every attempt not picked: preview, then y",
            "  c        cancel the running attempts",
            "  N        new fan-out        Esc    back to the list",
        ],
        Screen::Form => &[
            "New fan-out",
            "  Tab/Down next field      Shift+Tab/Up previous field",
            "  On an attempt: <-/-> agent, a account, o role, + add, - remove",
            "  Ctrl+S or Enter on Start starts it     Esc back",
        ],
    };
    lines.iter().map(|l| (*l).to_owned()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use poimen_protocol::v2::fanout::{AttemptInfo, AttemptState, ChecksState};

    fn info() -> FanoutInfo {
        let attempt = |index| AttemptInfo {
            index,
            spec: AttemptSpec {
                vendor: "claude".into(),
                account: None,
                role: None,
                mode: None,
            },
            thread: Some(Uuid::from_u128(index.into())),
            worktree: Some(format!("/tmp/w{index}")),
            branch: None,
            state: AttemptState::Finished,
            reason: String::new(),
            checks: ChecksState::None,
            checks_exit: None,
            checks_ms: None,
            started_ms: None,
            finished_ms: None,
            files: None,
            added: None,
            removed: None,
            tokens: None,
            cost_micros: None,
        };
        FanoutInfo {
            fanout: Uuid::from_u128(0x01a2),
            workspace: "w1".into(),
            base_rev: "3f2c1a".into(),
            base_branch: "main".into(),
            task: "add retry".into(),
            checks: vec![],
            state: FanoutState::Done,
            winner: None,
            pull_request: None,
            created_ms: 1,
            attempts: vec![attempt(1), attempt(2)],
        }
    }

    fn key(studio: &mut FanoutStudio, code: KeyCode) -> FanoutEffect {
        studio.handle_key(KeyEvent::from(code))
    }

    fn draft() -> PullDraft {
        serde_json::from_value(serde_json::json!({
            "worktree": Uuid::from_u128(9), "version": "v", "remote": "origin",
            "host": "github.com", "repository": "o/r", "branch": "fanout/1",
            "base": "main", "head": "abc", "commits": [], "commits_total": 0,
            "title": "add retry", "description": "the task", "uncommitted": true,
            "links": [],
        }))
        .unwrap()
    }

    #[test]
    fn pick_needs_two_keys() {
        let mut studio = FanoutStudio::new(vec!["claude".into()], vec![], vec![]);
        studio.show(info());
        assert_eq!(
            key(&mut studio, KeyCode::Char('p')),
            FanoutEffect::PreviewPick(1)
        );
        // Nothing to confirm before the preview arrives.
        assert_eq!(key(&mut studio, KeyCode::Char('y')), FanoutEffect::Stay);
        studio.apply(FanoutUpdate::PickPreview(
            studio.ask_id(),
            Ok((draft(), "token".into())),
        ));
        assert_eq!(studio.asked(), Some(&[1][..]));
        assert_eq!(
            key(&mut studio, KeyCode::Char('y')),
            FanoutEffect::ConfirmPick("token".into())
        );

        let mut studio = FanoutStudio::new(vec!["claude".into()], vec![], vec![]);
        studio.show(info());
        key(&mut studio, KeyCode::Char('j'));
        assert_eq!(
            key(&mut studio, KeyCode::Char('p')),
            FanoutEffect::PreviewPick(2)
        );
        studio.apply(FanoutUpdate::PickPreview(
            studio.ask_id(),
            Ok((draft(), "token".into())),
        ));
        assert_eq!(key(&mut studio, KeyCode::Esc), FanoutEffect::Stay);
        assert_eq!(studio.asked(), None);
        assert_eq!(key(&mut studio, KeyCode::Char('y')), FanoutEffect::Stay);
    }

    #[test]
    fn discard_and_the_other_keys() {
        let mut studio = FanoutStudio::new(vec!["claude".into()], vec![], vec![]);
        studio.show(info());
        let uid = Uuid::from_u128(1);
        assert_eq!(
            key(&mut studio, KeyCode::Enter),
            FanoutEffect::OpenChat(uid)
        );
        assert_eq!(
            key(&mut studio, KeyCode::Char('d')),
            FanoutEffect::ShowDiff(1)
        );
        assert_eq!(key(&mut studio, KeyCode::Char('c')), FanoutEffect::Cancel);
        assert_eq!(key(&mut studio, KeyCode::Char('r')), FanoutEffect::Refresh);
        let item = DiscardItem {
            index: 2,
            worktree: "/tmp/w2".into(),
            branch: "fanout/2".into(),
            dirty: true,
            unmerged: false,
            missing: false,
        };
        assert_eq!(
            key(&mut studio, KeyCode::Char('X')),
            FanoutEffect::PreviewDiscard(vec![])
        );
        studio.apply(FanoutUpdate::DiscardPreview(
            studio.ask_id(),
            Ok((vec![item.clone()], "t".into())),
        ));
        assert_eq!(key(&mut studio, KeyCode::Esc), FanoutEffect::Stay);
        assert_eq!(key(&mut studio, KeyCode::Char('y')), FanoutEffect::Stay);
        key(&mut studio, KeyCode::Char('j'));
        assert_eq!(
            key(&mut studio, KeyCode::Char('x')),
            FanoutEffect::PreviewDiscard(vec![2])
        );
        assert_eq!(studio.asked(), Some(&[2][..]));
        studio.apply(FanoutUpdate::DiscardPreview(
            studio.ask_id(),
            Ok((vec![item], "t".into())),
        ));
        assert!(
            studio
                .body(80, true)
                .0
                .iter()
                .any(|l| l.contains("[uncommitted changes]"))
        );
        assert_eq!(
            key(&mut studio, KeyCode::Char('y')),
            FanoutEffect::ConfirmDiscard("t".into())
        );
        let control = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
        assert_eq!(studio.handle_key(control('\\')), FanoutEffect::Close);
    }

    #[test]
    fn an_ask_takes_only_its_own_answers() {
        let mut studio = FanoutStudio::new(vec!["claude".into()], vec![], vec![]);
        studio.show(info());
        key(&mut studio, KeyCode::Char('p'));
        let first = studio.ask_id();
        key(&mut studio, KeyCode::Esc);
        key(&mut studio, KeyCode::Char('j'));
        key(&mut studio, KeyCode::Char('p'));
        let second = studio.ask_id();
        // Attempt 1's preview, late: not attempt 2's.
        studio.apply(FanoutUpdate::PickPreview(first, Ok((draft(), "t1".into()))));
        assert_eq!(key(&mut studio, KeyCode::Char('y')), FanoutEffect::Stay);
        studio.apply(FanoutUpdate::PickPreview(first, Err("conflict: x".into())));
        assert_eq!(studio.asked(), Some(&[2][..]));
        // Nor a discard's, empty or not.
        key(&mut studio, KeyCode::Esc);
        key(&mut studio, KeyCode::Char('X'));
        let discard = studio.ask_id();
        key(&mut studio, KeyCode::Esc);
        key(&mut studio, KeyCode::Char('p'));
        let pick = studio.ask_id();
        studio.apply(FanoutUpdate::DiscardPreview(
            discard,
            Ok((vec![], "t".into())),
        ));
        studio.apply(FanoutUpdate::DiscardPreview(pick, Ok((vec![], "t".into()))));
        assert_eq!(studio.asked(), Some(&[2][..]));
        assert!(studio.notice.is_empty());
        assert_ne!(second, pick);
        studio.apply(FanoutUpdate::PickPreview(pick, Ok((draft(), "t2".into()))));
        assert_eq!(
            key(&mut studio, KeyCode::Char('y')),
            FanoutEffect::ConfirmPick("t2".into())
        );

        // Publishing: another answer does not end it, its own does.
        let mut fanout = info();
        studio.apply(FanoutUpdate::Done(Err("conflict: late".into())));
        studio.apply(FanoutUpdate::Discarded(
            discard,
            Err("git_failed: x".into()),
        ));
        studio.apply(FanoutUpdate::PickPreview(pick, Err("late".into())));
        assert!(
            studio
                .busy
                .is_some_and(|(_, b)| b.starts_with("Publishing"))
        );
        assert_eq!(key(&mut studio, KeyCode::Char('p')), FanoutEffect::Stay);
        fanout.state = FanoutState::Picked;
        let url = "https://github.com/o/r/pull/1".to_owned();
        studio.apply(FanoutUpdate::Picked(pick, Ok((fanout, url))));
        assert!(studio.busy.is_none() && studio.asked().is_none());
        assert_eq!(studio.notice, "Published https://github.com/o/r/pull/1");
    }

    #[test]
    fn form_starts_with_the_chosen_attempts() {
        let accounts = vec![("codex".to_owned(), "trabajo".to_owned())];
        let vendors = vec!["claude".into(), "codex".into()];
        let mut studio = FanoutStudio::new(vendors, accounts, vec!["reviewer".into()]);
        key(&mut studio, KeyCode::Char('N'));
        // Empty task: no start.
        let ctrl_s = KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL);
        assert_eq!(studio.handle_key(ctrl_s), FanoutEffect::Stay);
        for c in "fix it".chars() {
            key(&mut studio, KeyCode::Char(c));
        }
        key(&mut studio, KeyCode::Tab); // attempt 1: claude
        key(&mut studio, KeyCode::Char('o'));
        key(&mut studio, KeyCode::Tab); // attempt 2: codex
        key(&mut studio, KeyCode::Char('a'));
        key(&mut studio, KeyCode::Char('+')); // attempt 3: claude
        key(&mut studio, KeyCode::Tab); // checks
        for c in "cargo test".chars() {
            key(&mut studio, KeyCode::Char(c));
        }
        key(&mut studio, KeyCode::Tab);
        let spec = |vendor: &str, account: Option<&str>, role: Option<&str>| AttemptSpec {
            vendor: vendor.into(),
            account: account.map(Into::into),
            role: role.map(Into::into),
            mode: None,
        };
        assert_eq!(
            key(&mut studio, KeyCode::Enter),
            FanoutEffect::Start(FanoutStartForm {
                task: "fix it".into(),
                attempts: vec![
                    spec("claude", None, Some("reviewer")),
                    spec("codex", Some("trabajo"), None),
                    spec("claude", None, None),
                ],
                checks: Some("cargo test".into()),
            })
        );
    }

    #[test]
    fn every_screen_fits_80_columns_in_ascii() {
        let backend = ratatui::backend::TestBackend::new(80, 24);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        let mut studio = FanoutStudio::new(vec!["claude".into()], vec![], vec![]);
        studio.show(info());
        let mut screens = vec![];
        for code in [None, Some('?'), Some('?'), Some('N'), Some('\u{1b}')] {
            if let Some(c) = code {
                let code = if c == '\u{1b}' {
                    KeyCode::Esc
                } else {
                    KeyCode::Char(c)
                };
                key(&mut studio, code);
            }
            terminal.draw(|f| studio.render(f, f.area(), true)).unwrap();
            let buffer = terminal.backend().buffer().clone();
            let text: String = buffer.content.iter().map(|c| c.symbol()).collect();
            assert!(text.is_ascii(), "{text}");
            screens.push(text);
        }
        assert!(screens[0].contains("Enter open in :chat  d diff  p pick"));
        assert!(screens[1].contains("X        discard every attempt not picked"));
        assert!(screens[3].contains("[ Start ]"));
    }

    #[test]
    fn mouse_click_and_wheel_navigate_list_compare_and_form() {
        let backend = ratatui::backend::TestBackend::new(80, 24);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        let mut studio = FanoutStudio::new(vec!["claude".into(), "codex".into()], vec![], vec![]);
        let f1 = info();
        let mut f2 = info();
        f2.fanout = Uuid::now_v7();
        let expected_thread = f1.attempts[1].thread.unwrap();
        studio.apply(FanoutUpdate::Listed(Ok(vec![f1, f2])));
        terminal.draw(|f| studio.render(f, f.area(), true)).unwrap();

        let mouse = |kind, column, row| {
            Event::Mouse(MouseEvent {
                kind,
                column,
                row,
                modifiers: KeyModifiers::NONE,
            })
        };

        // Wheel down moves selection in List to row 1; click row 0 selects it; second click compares.
        assert_eq!(
            studio.handle_event(&mouse(MouseEventKind::ScrollDown, 10, 3)),
            FanoutEffect::Stay
        );
        assert_eq!(studio.selected, 1);
        assert_eq!(
            studio.handle_event(&mouse(MouseEventKind::Down(MouseButton::Left), 10, 2)),
            FanoutEffect::Stay
        );
        assert_eq!(studio.selected, 0);
        assert_eq!(
            studio.handle_event(&mouse(MouseEventKind::Down(MouseButton::Left), 10, 2)),
            FanoutEffect::Refresh
        );
        assert_eq!(studio.screen, Screen::Compare);

        // In Compare, click attempt row 2 (index 1, screen row = border(1) + header(2) + 1 = 4).
        terminal.draw(|f| studio.render(f, f.area(), true)).unwrap();
        assert_eq!(
            studio.handle_event(&mouse(MouseEventKind::Down(MouseButton::Left), 10, 4)),
            FanoutEffect::Stay
        );
        assert_eq!(studio.attempt, 1);
        assert_eq!(
            studio.handle_event(&mouse(MouseEventKind::Down(MouseButton::Left), 10, 4)),
            FanoutEffect::OpenChat(expected_thread)
        );
    }
}
