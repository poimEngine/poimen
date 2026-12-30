//! Operator inbox. Only the worker touches the control socket. A draft pins
//! the original question ID even if another run becomes ready meanwhile.
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use poimen_domain::topology::WorkspaceId;
use poimen_sdk::{
    ControlClient,
    control::{Operation, Reply, Uuid},
    work::{Snapshot, question},
};
use std::{
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, SyncSender, TryRecvError},
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Default)]
pub struct Display {
    pub(crate) workspace: String,
    pub(crate) title: String,
    pub(crate) prompt: String,
    pub(crate) lines: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Item {
    Run,
    Question(Uuid),
    Answer(Uuid),
    Output(String),
}
#[derive(Clone, Debug)]
struct Row {
    uid: Uuid,
    version: u64,
    item: Item,
    text: String,
}
enum Update {
    Rows(Vec<Row>),
    Notice(String),
    Detail(Vec<String>),
    Offline(String),
}

enum Mode {
    Browse,
    Compose(Uuid, String),
    Confirm(Box<Operation>),
    Detail,
    Sending,
}

pub(crate) struct Console {
    queue: SyncSender<Operation>,
    updates: Receiver<Update>,
    rows: Vec<Row>,
    mode: Mode,
    note: String,
}

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(8)
}
fn clean(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_control() || matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}') {
                ' '
            } else {
                c
            }
        })
        .collect()
}
fn wrapped(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.split('\n') {
        let safe: Vec<char> = clean(line.trim_end_matches('\r')).chars().collect();
        if safe.is_empty() {
            out.push(String::new());
            continue;
        }
        for part in safe.chunks(60) {
            out.push(part.iter().collect());
        }
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

fn rows(
    client: &mut ControlClient,
    ws: &str,
    snapshot: &Snapshot,
) -> Result<Vec<Row>, poimen_sdk::ControlError> {
    let mut rows = Vec::new();
    let until = deadline();
    for run in &snapshot.runs {
        let mut add = |item: Item, text: String| {
            for text in wrapped(&text) {
                rows.push(Row {
                    uid: run.uid,
                    version: run.version,
                    item: item.clone(),
                    text,
                });
            }
        };
        add(
            Item::Run,
            format!("{}  {}  {}", run.phase, run.reason, run.uid),
        );
        add(Item::Run, format!("Goal [{}]  {}", run.revision, run.goal));
        for &id in &run.pending {
            let q = match question(client, ws, id, until) {
                Ok(q) => q,
                Err(poimen_sdk::ControlError::Rejected { code, .. }) if code == "not_found" => {
                    continue;
                }
                Err(e) => return Err(e),
            };
            if q.phase == "waiting" {
                add(Item::Question(id), format!("? {}  {}", q.node, q.text));
            }
        }
        for &id in &run.answered {
            add(Item::Answer(id), format!("Answered  {id}  [Enter]"));
        }
        for n in &run.nodes {
            let done = n.phase == "done";
            let item = if done {
                Item::Output(n.name.clone())
            } else {
                Item::Run
            };
            add(
                item,
                format!(
                    "  {}  {}  {}  {}",
                    n.name,
                    n.phase,
                    n.format,
                    if done { "[Enter]" } else { &n.reason }
                ),
            );
        }
    }
    Ok(rows)
}

fn send(client: &mut ControlClient, op: Operation) -> (Update, bool) {
    let label = match &op {
        Operation::WorkAnswer { .. } => "Answer saved",
        Operation::Cancel { .. } => "Cancellation requested",
        Operation::PatternResume { .. } => "Resume requested",
        _ => "Started",
    };
    match client.call_until(op, deadline()) {
        Ok(Reply::Committed { uid, .. }) => (Update::Notice(format!("{label}  {uid}")), false),
        Ok(Reply::PatternValue {
            node,
            format,
            payload,
            sha256,
            ..
        }) => {
            let mut lines = wrapped(&format!("Result  {node}  {format}"));
            lines.extend(wrapped(&payload));
            lines.extend(wrapped(&format!("SHA-256  {sha256}")));
            (Update::Detail(lines), false)
        }
        Ok(Reply::Question { question: q }) => {
            let mut lines = wrapped(&format!("{}  {}", q.node, q.text));
            lines.extend(wrapped(&format!(
                "Answer  {}",
                q.answer.unwrap_or_default()
            )));
            (Update::Detail(lines), false)
        }
        Ok(_) => (Update::Notice("Unexpected reply".into()), false),
        Err(e) => {
            let reconnect = !matches!(e, poimen_sdk::ControlError::Rejected { .. });
            (Update::Notice(format!("Operation failed  {e}")), reconnect)
        }
    }
}

fn follow(
    socket: PathBuf,
    ws: &str,
    requests: Receiver<Operation>,
    updates: &SyncSender<Update>,
) -> Result<(), poimen_sdk::ControlError> {
    let mut client = ControlClient::connect_until(&socket, deadline())?;
    let mut failures: u8 = 0;
    loop {
        let mut snapshot = match Snapshot::list(&mut client, ws, None, deadline()) {
            Ok(s) => s,
            Err(e) if !matches!(e, poimen_sdk::ControlError::Rejected { .. }) && failures < 3 => {
                failures += 1;
                std::thread::sleep(Duration::from_millis(150 * u64::from(failures)));
                client = ControlClient::connect_until(&socket, deadline())?;
                continue;
            }
            Err(e) => return Err(e),
        };
        let list = match rows(&mut client, ws, &snapshot) {
            Ok(r) => {
                failures = 0;
                r
            }
            Err(e) if !matches!(e, poimen_sdk::ControlError::Rejected { .. }) && failures < 3 => {
                failures += 1;
                std::thread::sleep(Duration::from_millis(150 * u64::from(failures)));
                client = ControlClient::connect_until(&socket, deadline())?;
                continue;
            }
            Err(e) => return Err(e),
        };
        if updates.send(Update::Rows(list)).is_err() {
            return Ok(());
        }
        loop {
            match requests.try_recv() {
                Ok(operation) => {
                    let (update, reconnect) = send(&mut client, operation);
                    if updates.send(update).is_err() {
                        return Ok(());
                    }
                    if reconnect {
                        client = ControlClient::connect_until(&socket, deadline())?;
                    }
                    break;
                }
                Err(TryRecvError::Disconnected) => return Ok(()),
                Err(TryRecvError::Empty) => {}
            }
            match snapshot.changed(&mut client, None, Uuid::now_v7(), 180) {
                Ok(true) => break,
                Ok(false) => {}
                Err(e)
                    if !matches!(e, poimen_sdk::ControlError::Rejected { .. }) && failures < 3 =>
                {
                    failures += 1;
                    std::thread::sleep(Duration::from_millis(150 * u64::from(failures)));
                    client = ControlClient::connect_until(&socket, deadline())?;
                    break;
                }
                Err(e) => return Err(e),
            }
        }
    }
}

impl Console {
    pub(crate) fn open(
        runtime: &Path,
        active: Option<WorkspaceId>,
        active_cwd: Option<PathBuf>,
        config: &poimen_config::Config,
        args: &[String],
        view: &mut Display,
    ) -> Result<Self, String> {
        let workspace = match args {
            [w] => w
                .parse::<WorkspaceId>()
                .map_err(|_| "usage: :work [workspace] | :work submit FILE REV GOAL")?,
            _ => active.ok_or("no workspace, use :work w1")?,
        }
        .to_string();
        *view = Display {
            workspace: workspace.clone(),
            title: "Loading".into(),
            ..Default::default()
        };
        let mode = match args {
            [] | [_] => Mode::Browse,
            [cmd, file, rev, words @ ..] if cmd == "submit" && !words.is_empty() => {
                let flow = poimen_config::catalog::load_reference(file)?;
                let goal = words.join(" ");
                let base_dir = match active_cwd {
                    Some(dir) if dir.is_dir() => dir,
                    _ => std::env::current_dir().map_err(|e| e.to_string())?,
                };
                let cwd = base_dir
                    .canonicalize()
                    .unwrap_or(base_dir)
                    .into_os_string()
                    .into_string()
                    .map_err(|_| "invalid directory")?;
                view.title = "Start flow? y confirm | Esc cancel".into();
                view.prompt = "Local roles may use external providers and quota".into();
                view.lines = wrapped(&format!("Goal [{rev}]  {goal}"));
                view.lines.extend(wrapped(&format!("Directory  {cwd}")));
                view.lines.extend(wrapped(&format!(
                    "Flow  {file}  Coordinator  {}",
                    flow.coordinator
                )));
                view.lines
                    .push("Inputs: goal, role brief, skills and predecessor results".into());
                view.lines
                    .push("Limits: 3 consultations per node, 8192 bytes per result".into());
                let mut inputs = std::collections::BTreeMap::<_, Vec<_>>::new();
                for edge in &flow.edges {
                    inputs.entry(&edge.to).or_default().push(edge);
                }
                for n in &flow.nodes {
                    let role = config
                        .roles
                        .get(&n.role)
                        .ok_or_else(|| format!("unknown role {}", n.role))?;
                    view.lines
                        .extend(wrapped(&format!("{}  {} -> {}", n.id, n.role, n.output)));
                    view.lines.extend(wrapped(&format!(
                        "  {}  ceiling {}  worktree {}  spawn {}",
                        role.vendor,
                        role.permission_ceiling.as_str(),
                        role.worktree,
                        role.can_spawn
                    )));
                    for edge in inputs.remove(&n.id).unwrap_or_default() {
                        view.lines
                            .extend(wrapped(&format!("  {} <- {}", edge.input, edge.from)));
                    }
                }
                Mode::Confirm(Box::new(Operation::PatternStart {
                    request_id: Uuid::now_v7(),
                    workspace: workspace.clone(),
                    cwd,
                    flow,
                    input_revision: rev.clone(),
                    goal,
                }))
            }
            _ => return Err("usage: :work [workspace] | :work submit FILE REV GOAL".into()),
        };
        let (queue, requests) = mpsc::sync_channel(1);
        let (tx, updates) = mpsc::sync_channel(2);
        let socket = poimen_daemon::socket_path(runtime);
        std::thread::Builder::new()
            .name("work-watch".into())
            .spawn(move || {
                if let Err(e) = follow(socket, &workspace, requests, &tx) {
                    let _ = tx.send(Update::Offline(e.to_string()));
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            queue,
            updates,
            mode,
            rows: Vec::new(),
            note: String::new(),
        })
    }

    fn browse(&self, view: &mut Display) {
        view.title = "j/k move | a answer | Enter view | x cancel | r resume".into();
        view.prompt = if self.note.is_empty() {
            "Esc close   :work submit FILE REV GOAL".into()
        } else {
            clean(&self.note)
        };
        view.lines = self.rows.iter().map(|row| row.text.clone()).collect();
        if view.lines.is_empty() {
            view.lines.push("No managed runs in this workspace".into());
        }
    }

    pub(crate) fn tick(&mut self, view: &mut Display, selected: &mut usize) -> bool {
        let mut dirty = false;
        while let Ok(update) = self.updates.try_recv() {
            dirty = true;
            match update {
                Update::Rows(rows) => {
                    if matches!(self.mode, Mode::Browse) {
                        let new_question = rows.iter().any(|r| matches!(r.item, Item::Question(_)))
                            && !self
                                .rows
                                .iter()
                                .any(|r| matches!(r.item, Item::Question(_)));
                        let old = self.rows.get(*selected).filter(|_| !new_question);
                        *selected = old
                            .and_then(|r| {
                                rows.iter()
                                    .position(|v| {
                                        v.uid == r.uid && v.item == r.item && v.text == r.text
                                    })
                                    .or_else(|| {
                                        rows.iter().position(|v| v.uid == r.uid && v.item == r.item)
                                    })
                            })
                            .or_else(|| {
                                rows.iter()
                                    .position(|r| matches!(r.item, Item::Question(_)))
                            })
                            .unwrap_or(0);
                    }
                    self.rows = rows;
                }
                Update::Notice(note) => {
                    self.mode = Mode::Browse;
                    self.note = note;
                    *selected = 0;
                }
                Update::Detail(lines) => {
                    self.mode = Mode::Detail;
                    view.lines = lines;
                    view.title = "Evidence | j/k scroll | Esc back".into();
                    view.prompt.clear();
                    *selected = 0;
                }
                Update::Offline(e) => {
                    self.rows.clear();
                    self.mode = Mode::Browse;
                    self.note = format!("Disconnected  {e}");
                }
            }
        }
        if dirty && matches!(self.mode, Mode::Browse) {
            self.browse(view);
        }
        dirty
    }

    fn submit(&mut self, view: &mut Display, op: Operation) {
        if self.queue.try_send(op).is_ok() {
            view.title = "Waiting for receipt".into();
            view.prompt.clear();
            self.mode = Mode::Sending;
        } else {
            self.note = "Connection closed, reopen :work".into();
            self.mode = Mode::Browse;
            self.browse(view);
        }
    }

    /// Returns true only when the operator closes the whole view.
    pub(crate) fn key(&mut self, key: KeyEvent, view: &mut Display, index: &mut usize) -> bool {
        let code = key.code;
        if matches!(self.mode, Mode::Sending) {
            return false;
        }
        if code == KeyCode::Esc {
            if matches!(&self.mode, Mode::Browse)
                || matches!(
                    &self.mode,
                    Mode::Confirm(op) if matches!(op.as_ref(), Operation::PatternStart { .. })
                )
            {
                return true;
            }
            self.mode = Mode::Browse;
            self.browse(view);
            *index = 0;
            return false;
        }
        if let Mode::Compose(uid, text) = &mut self.mode {
            match code {
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.mode = Mode::Browse;
                    self.browse(view);
                    *index = 0;
                    return false;
                }
                KeyCode::Enter if !text.trim().is_empty() => {
                    let op = Operation::WorkAnswer {
                        workspace: view.workspace.clone(),
                        request_id: Uuid::now_v7(),
                        question_uid: *uid,
                        text: text.clone(),
                    };
                    self.submit(view, op);
                    return false;
                }
                KeyCode::Backspace => {
                    text.pop();
                }
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => text.clear(),
                KeyCode::Char(c)
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                        && !c.is_control()
                        && text.len() + c.len_utf8() <= 8192 =>
                {
                    text.push(c)
                }
                _ => {}
            }
            let start = text.char_indices().rev().nth(52).map_or(0, |(i, _)| i);
            view.prompt = format!("Answer > {}_", clean(&text[start..]));
            return false;
        }
        match code {
            KeyCode::Char('j') | KeyCode::Down => {
                *index = (*index + 1).min(view.lines.len().saturating_sub(1))
            }
            KeyCode::Char('k') | KeyCode::Up => *index = index.saturating_sub(1),
            KeyCode::Char('y') if matches!(self.mode, Mode::Confirm(_)) => {
                if let Mode::Confirm(op) = std::mem::replace(&mut self.mode, Mode::Sending) {
                    self.submit(view, *op);
                }
            }
            KeyCode::Char('n') if matches!(self.mode, Mode::Confirm(_)) => {
                if matches!(
                    &self.mode,
                    Mode::Confirm(op) if matches!(op.as_ref(), Operation::PatternStart { .. })
                ) {
                    return true;
                }
                self.mode = Mode::Browse;
                self.browse(view);
                *index = 0;
            }
            KeyCode::Char('q') => {
                if matches!(&self.mode, Mode::Browse)
                    || matches!(
                        &self.mode,
                        Mode::Confirm(op) if matches!(op.as_ref(), Operation::PatternStart { .. })
                    )
                {
                    return true;
                }
                self.mode = Mode::Browse;
                self.browse(view);
                *index = 0;
            }
            _ if !matches!(self.mode, Mode::Browse) => {}
            _ => {
                let Some(row) = self.rows.get(*index) else {
                    return false;
                };
                let workspace = view.workspace.clone();
                let run_uid = row.uid;
                let expected_version = row.version;
                let request_id = Uuid::now_v7();
                match (code, &row.item) {
                    (KeyCode::Char('a') | KeyCode::Enter, Item::Question(id)) => {
                        self.mode = Mode::Compose(*id, String::new());
                        view.title = "Reply | Enter send | Esc discard".into();
                        view.prompt = "Answer > _".into();
                    }
                    (KeyCode::Enter, Item::Answer(id)) => self.submit(
                        view,
                        Operation::WorkQuestion {
                            workspace,
                            question_uid: *id,
                        },
                    ),
                    (KeyCode::Enter, Item::Output(node)) => self.submit(
                        view,
                        Operation::PatternOutput {
                            workspace,
                            run_uid,
                            node: node.clone(),
                        },
                    ),
                    (KeyCode::Char(c @ ('x' | 'r')), _) => {
                        let op = if c == 'x' {
                            Operation::Cancel {
                                workspace,
                                run_uid,
                                request_id,
                                expected_version,
                            }
                        } else {
                            Operation::PatternResume {
                                workspace,
                                run_uid,
                                request_id,
                                expected_version,
                            }
                        };
                        self.mode = Mode::Confirm(Box::new(op));
                        view.title = "y confirm | Esc back".into();
                        view.prompt =
                            format!("{} {run_uid}?", if c == 'x' { "Cancel" } else { "Resume" });
                    }
                    _ => {}
                }
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_console(mode: Mode) -> Console {
        let (queue, _rx) = mpsc::sync_channel(1);
        let (_tx, updates) = mpsc::sync_channel(1);
        Console {
            queue,
            updates,
            rows: Vec::new(),
            mode,
            note: String::new(),
        }
    }

    #[test]
    fn wrapped_preserves_newlines_empty_lines_and_strips_bidi() {
        assert_eq!(wrapped("a\n\nb\u{202e}c"), vec!["a", "", "b c"]);
        assert_eq!(wrapped(""), vec![""]);
    }

    #[test]
    fn composer_ignores_ctrl_alt_chars_and_cancels_on_ctrl_c() {
        let mut c = test_console(Mode::Compose(Uuid::now_v7(), "hi".into()));
        let mut view = Display::default();
        let mut idx = 0;
        assert!(!c.key(
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL),
            &mut view,
            &mut idx
        ));
        assert!(matches!(&c.mode, Mode::Compose(_, t) if t == "hi"));
        assert!(!c.key(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &mut view,
            &mut idx
        ));
        assert!(matches!(c.mode, Mode::Browse));
    }

    #[test]
    fn detail_q_returns_to_browse_and_sending_blocks_esc() {
        let mut view = Display::default();
        let mut idx = 0;
        let mut detail = test_console(Mode::Detail);
        assert!(!detail.key(
            KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE),
            &mut view,
            &mut idx
        ));
        assert!(matches!(detail.mode, Mode::Browse));

        let mut sending = test_console(Mode::Sending);
        assert!(!sending.key(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut view,
            &mut idx
        ));
        assert!(matches!(sending.mode, Mode::Sending));

        let mut confirm = test_console(Mode::Confirm(Box::new(Operation::Cancel {
            workspace: "w1".into(),
            run_uid: Uuid::now_v7(),
            request_id: Uuid::now_v7(),
            expected_version: 1,
        })));
        assert!(!confirm.key(
            KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE),
            &mut view,
            &mut idx
        ));
        assert!(matches!(confirm.mode, Mode::Browse));
    }
}
