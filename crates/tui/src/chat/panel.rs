//! Focus-local pickers. A search result identifies a retained item rather
//! than a row number, so live output cannot redirect a jump to another turn.
use super::*;
use crate::layout::actions::normalize;
use files::Browser;
use ratatui::{
    Frame,
    layout::Rect,
    style::{Modifier, Style},
    text::Line,
    widgets::Paragraph,
};
use text::{fit, line};

const ACTIONS: &[(KeyCode, &str, &str)] = &[
    (KeyCode::Char('i'), "Write a message", "compose draft"),
    (KeyCode::Char('/'), "Find a turn", "search history"),
    (KeyCode::Char('R'), "Reply with a quote", "respond message"),
    (KeyCode::Char('y'), "Copy focused message", "clipboard"),
    (KeyCode::Tab, "Switch Terminal / Chat", "change view"),
    (
        KeyCode::Char('A'),
        "Attach a file (Ctrl-O)",
        "attachments images upload",
    ),
    (
        KeyCode::Char('a'),
        "Review a pending request",
        "approval question",
    ),
    (
        KeyCode::Char('Q'),
        "Review queued messages",
        "queue pending",
    ),
    (KeyCode::Char('M'), "Review permissions", "access mode"),
    (
        KeyCode::Char('U'),
        "Inspect usage and cost",
        "spending tokens",
    ),
    (
        KeyCode::Char('d'),
        "Inspect changes or restore a turn",
        "diff undo checkpoint",
    ),
    (KeyCode::Char('f'), "Fork from this turn", "branch thread"),
    (
        KeyCode::Char('L'),
        "Review a usage limit or switch provider",
        "continue handoff",
    ),
    (
        KeyCode::Char('r'),
        "Rename conversation",
        "change title thread",
    ),
    (KeyCode::Char('X'), "Close the agent...", "stop process"),
];

pub(super) enum Page {
    Actions,
    Turns,
    Rename,
    Close,
    Files(Browser),
    Review,
}

pub(super) struct Panel {
    page: Page,
    query: String,
    at: usize,
    // Snapshot when opening, so incoming turns do not move the selection.
    turns: Vec<TurnText>,
    /// A typed @path is only completed after a deliberate selection.
    mention: Option<std::ops::Range<usize>>,
}

struct TurnText {
    turn: Uuid,
    id: String,
    text: String,
    folded: String,
}

enum Target {
    Key(KeyCode),
    Item(Uuid, String),
    File(String),
    Remove(usize),
}

struct Row(String, Target);

impl Panel {
    pub fn new(page: Page) -> Self {
        Self {
            page,
            query: String::new(),
            at: 0,
            turns: vec![],
            mention: None,
        }
    }

    pub fn files(browser: Browser, draft: Option<&Draft>) -> Self {
        let mut panel = Self::new(Page::Files(browser));
        if let Some(draft) = draft
            && let Some(word) = draft.text[..draft.at].split_whitespace().next_back()
            && let Some(path) = word.strip_prefix('@')
            && draft.text[..draft.at].ends_with(word)
            && draft.text[draft.at..]
                .chars()
                .next()
                .is_none_or(char::is_whitespace)
        {
            panel.mention = Some(draft.at - path.len()..draft.at);
            if let Some((parent, fragment)) = path.rsplit_once('/')
                && !parent.is_empty()
                && let Page::Files(browser) = &mut panel.page
                && browser.visit(parent).is_ok()
            {
                panel.insert(fragment);
            } else {
                panel.insert(path);
            }
        }
        panel
    }

    pub fn turns(talk: &Talk) -> Self {
        let mut panel = Self::new(Page::Turns);
        for item in talk
            .items
            .iter()
            .rev()
            .filter(|i| i.kind.is_some() && !i.text.is_empty())
        {
            let text = line(&item.text);
            panel.turns.push(TurnText {
                turn: item.turn,
                id: item.id.clone(),
                folded: normalize(&text),
                text,
            });
        }
        panel
    }

    fn accepts_text(&self) -> bool {
        !matches!(self.page, Page::Review | Page::Close)
    }

    pub fn insert(&mut self, text: &str) {
        if self.accepts_text() {
            let room = poimen_domain::thread::MAX_THREAD_TITLE.saturating_sub(self.query.len());
            let text = line(text);
            let mut end = room.min(text.len());
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            self.query.push_str(&text[..end]);
            self.at = 0;
        }
    }

    pub fn step(&mut self, by: isize) {
        self.at = self.at.saturating_add_signed(by);
    }

    fn rows(&self, files: &[Attachment]) -> Vec<Row> {
        let query = normalize(self.query.trim());
        let matches = |s: &str| {
            let s = normalize(s);
            query.split_whitespace().all(|word| s.contains(word))
        };
        match &self.page {
            Page::Actions => ACTIONS
                .iter()
                .filter(|(_, name, aliases)| matches(&format!("{name} {aliases}")))
                .map(|(key, name, _)| {
                    let shortcut = key.to_string();
                    Row(format!("{shortcut:<4}{name}"), Target::Key(*key))
                })
                .collect(),
            Page::Turns => {
                let mut out = vec![];
                let mut previous = None;
                for TurnText {
                    turn,
                    id,
                    text,
                    folded,
                } in &self.turns
                {
                    if Some(turn) == previous {
                        continue;
                    }
                    let Some(offset) = folded.find(&query) else {
                        continue;
                    };
                    let start = text
                        .char_indices()
                        .nth(folded[..offset].chars().count().saturating_sub(14))
                        .map_or(0, |(at, _)| at);
                    let prefix = if start > 0 { "..." } else { "" };
                    let snippet: String = text[start..].chars().take(180).collect();
                    out.push(Row(
                        format!("{}  {prefix}{snippet}", view::short(*turn)),
                        Target::Item(*turn, id.clone()),
                    ));
                    previous = Some(turn);
                }
                out
            }
            Page::Files(browser) => {
                let mut out: Vec<_> = files
                    .iter()
                    .enumerate()
                    .filter(|(_, f)| matches(&f.name))
                    .map(|(i, f)| Row(format!("[-] Remove  {}", f.label()), Target::Remove(i)))
                    .collect();
                out.extend(
                    browser
                        .entries
                        .iter()
                        .filter(|name| {
                            matches(name)
                                && !files
                                    .iter()
                                    .any(|f| f.name == format!("{}{name}", browser.directory))
                        })
                        .map(|name| Row(format!("[+] {name}"), Target::File(name.clone()))),
                );
                if let Some(i) = out
                    .iter()
                    .position(|row| matches!(&row.1, Target::File(name) if name == &self.query))
                {
                    out[..=i].rotate_right(1);
                }
                if out.is_empty() && !self.query.is_empty() {
                    out.push(Row(
                        format!("[+] {}", self.query),
                        Target::File(self.query.clone()),
                    ));
                }
                out
            }
            Page::Review | Page::Close | Page::Rename => vec![],
        }
    }

    pub fn hint(&self) -> &'static str {
        match self.page {
            Page::Actions | Page::Turns => " Type to filter | Up/Down move | Enter open | Esc back",
            Page::Files(_) => " Type a path | Up/Down move | Enter open/add/remove | Esc back",
            Page::Review => " y send | Up/Down review | Delete remove all files | Esc edit",
            Page::Rename => " Enter save | Ctrl-U clear | Esc cancel",
            Page::Close => " y close agent | Esc cancel",
        }
    }

    pub fn render(
        &mut self,
        frame: &mut Frame<'_>,
        body: Rect,
        files: &[Attachment],
        info: Option<&ThreadInfo>,
        strong: Style,
    ) {
        let columns = usize::from(body.width);

        let (heading, mut lines) = match &self.page {
            Page::Close => (
                "Close the agent?".into(),
                vec![
                    "This stops the current turn and the agent process.".into(),
                    "History stays. The next agent starts without its memory.".into(),
                    "This also cancels any scheduled continuation.".into(),
                ],
            ),
            Page::Review => (
                format!("Send {} attachment(s) with this message?", files.len()),
                files
                    .iter()
                    .flat_map(|f| {
                        let label = f.label();
                        text::rows(&label, columns)
                            .into_iter()
                            .map(|r| label[r].to_owned())
                            .collect::<Vec<_>>()
                    })
                    .collect(),
            ),
            Page::Actions => ("Thread actions".into(), vec![]),
            Page::Turns => ("Find in loaded turns | newest first".into(), vec![]),
            Page::Files(browser) => {
                let more = if browser.limited {
                    " (partial list)"
                } else {
                    ""
                };
                (
                    format!("{} attached | ./{}{more}", files.len(), browser.directory),
                    vec![],
                )
            }
            Page::Rename => ("New conversation title".into(), vec![]),
        };
        let selectable = self.accepts_text() && !matches!(self.page, Page::Rename);
        if selectable {
            lines = self.rows(files).into_iter().map(|r| r.0).collect();
        }
        self.at = self.at.min(lines.len().saturating_sub(1));
        let mut out = vec![Line::from(fit(&heading, columns)).style(strong)];
        out.push(if self.accepts_text() {
            Line::from(fit(&format!("> {}_", self.query), columns))
        } else {
            Line::from(self.hint())
        });
        if selectable && lines.is_empty() {
            out.push(Line::from("No matches"));
        }
        if matches!(self.page, Page::Actions)
            && body.height >= 10
            && let Some(info) = info
        {
            let path = info.cwd.bytes().unwrap_or_default();
            let cwd = line(&String::from_utf8_lossy(&path));
            let status = format!(
                "{}  |  {} pending  |  {} queued  |  {}",
                line(&info.phase),
                info.requests,
                info.queued,
                cwd
            );
            out.insert(1, Line::from(fit(&status, columns)));
        }
        let height = usize::from(body.height).saturating_sub(out.len());
        let first = (self.at + 1).saturating_sub(height);
        for (i, label) in lines.into_iter().enumerate().skip(first).take(height) {
            let mut row = Line::from(fit(&label, columns));
            if selectable && i == self.at {
                row = row.style(Style::default().add_modifier(Modifier::REVERSED));
            }
            out.push(row);
        }
        frame.render_widget(Paragraph::new(out), body);
    }
}

impl Chat {
    pub(super) fn panel_key(&mut self, key: KeyEvent) -> After {
        let Some(talk) = &mut self.talk else {
            return After::Stay;
        };
        let Some(mut panel) = talk.panel.take() else {
            return After::Stay;
        };
        let thread = talk.thread;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let press = key.kind == KeyEventKind::Press;
        match key.code {
            KeyCode::Esc => return After::Stay,
            KeyCode::Char('c') if ctrl => return After::Stay,
            KeyCode::Up | KeyCode::BackTab => panel.step(-1),
            KeyCode::Down | KeyCode::Tab => panel.step(1),
            KeyCode::Delete if press && matches!(panel.page, Page::Review) => {
                self.files.remove(&thread);
                self.note = "Files removed from the draft".into();
                return After::Stay;
            }
            KeyCode::Char('y')
                if press && key.modifiers.is_empty() && matches!(panel.page, Page::Review) =>
            {
                self.submit(false);
                return After::Stay;
            }
            KeyCode::Char('y')
                if press && key.modifiers.is_empty() && matches!(panel.page, Page::Close) =>
            {
                self.order(Order::Close { thread });
                return After::Stay;
            }
            KeyCode::Enter if press && matches!(panel.page, Page::Rename) => {
                let title = panel.query.trim().to_owned();
                if !title.is_empty() {
                    self.order(Order::Rename { thread, title });
                    return After::Stay;
                }
                self.note = "Enter a title".into();
            }
            KeyCode::Enter if press && panel.accepts_text() => {
                let files = self.files.get(&thread).map_or(&[][..], Vec::as_slice);
                let rows = panel.rows(files);
                let at = panel.at.min(rows.len().saturating_sub(1));
                match rows.into_iter().nth(at).map(|row| row.1) {
                    Some(Target::Key(c)) => {
                        if !matches!(c, KeyCode::Tab | KeyCode::Char('A' | 'y')) {
                            talk.mode = Mode::Read;
                        }
                        return self.read_key(c);
                    }
                    Some(Target::Item(turn, id)) => {
                        if let Some(at) =
                            talk.items.iter().position(|i| i.turn == turn && i.id == id)
                        {
                            let item = &mut talk.items[at];
                            let query = normalize(panel.query.trim());
                            if !query.is_empty() && item.folds() {
                                item.open = true;
                                item.rows.clear();
                            }
                            talk.lay_out(self.size.0);
                            let row = talk.items[at]
                                .rows
                                .iter()
                                .position(|row| normalize(row).contains(&query))
                                .unwrap_or(0);
                            talk.spot = Some((at, row));
                        } else {
                            self.note = "Turn no longer in memory. Open search again".into();
                        }
                        return After::Stay;
                    }
                    Some(Target::Remove(i)) => {
                        self.files.get_mut(&thread).unwrap().remove(i);
                        panel.query.clear();
                        panel.at = 0;
                    }
                    Some(Target::File(name)) => {
                        let Page::Files(browser) = &mut panel.page else {
                            return After::Stay;
                        };
                        if name.ends_with('/') {
                            match browser.visit(&name) {
                                Ok(()) => {
                                    panel.query.clear();
                                    panel.at = 0;
                                }
                                Err(why) => self.note = why,
                            }
                        } else {
                            match browser.add(&name, self.files.entry(thread).or_default()) {
                                Ok(()) => {
                                    if let Some(range) = panel.mention
                                        && let Some(draft) = self.drafts.get_mut(&thread)
                                    {
                                        let selected = format!("{}{name}", browser.directory);
                                        draft.at = range.start + selected.len();
                                        draft.text.replace_range(range, &selected);
                                    }
                                    talk.mode = Mode::Write;
                                    return After::Stay;
                                }
                                Err(why) => self.note = why,
                            }
                        }
                    }
                    None => {}
                }
            }
            KeyCode::Char('u') if ctrl => {
                panel.query.clear();
                panel.at = 0;
            }
            KeyCode::Backspace => {
                panel.query.pop();
                panel.at = 0;
            }
            KeyCode::Char(c) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
                panel.insert(&c.to_string())
            }
            _ => {}
        }
        talk.panel = Some(panel);
        After::Stay
    }
}
