//! Unified Operations Studio for `poimen tui` (#558):
//! - `Tasks`: Backlog list & Kanban board, create, edit, import GitHub issue, archive, run with a
//!   pattern (with live box-and-arrow diagram preview) or with a single agent (`+ nuevo rol…`).
//! - `Runs`: Event run status & reason, live pattern diagram with per-node status, and pause /
//!   resume / stop with explicit confirmation.
//! - `Events`: Run topics, live messages, per-group consumer lag, replay from offset, text filter,
//!   and publish note.

use crate::patterns_studio::diagram::render_diagram;
use crate::patterns_studio::forms::{FormAction, FormField, FormKind, NEW_ROLE_OPTION, StudioForm};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, MouseButton, MouseEvent, MouseEventKind};
use poimen_config::Config;
use poimen_config::patterns::{ResolvedPattern, resolve_all_patterns};
use poimen_domain::flow::Flow;
use poimen_domain::topology::WorkspaceId;
use poimen_protocol::RequestBody;
use poimen_protocol::coordination::{EventRunAction, TaskAction, TopicAction};
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use serde_json::Value;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const ASCII_BORDER: ratatui::symbols::border::Set<'static> = ratatui::symbols::border::Set {
    top_left: "+",
    top_right: "+",
    bottom_left: "+",
    bottom_right: "+",
    vertical_left: "|",
    vertical_right: "|",
    horizontal_top: "-",
    horizontal_bottom: "-",
};

fn box_border(ascii: bool) -> ratatui::symbols::border::Set<'static> {
    if ascii {
        ASCII_BORDER
    } else {
        ratatui::symbols::border::ROUNDED
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpsTab {
    Tasks,
    Runs,
    Events,
}

impl OpsTab {
    pub fn label(self) -> &'static str {
        match self {
            Self::Tasks => "Tasks",
            Self::Runs => "Runs",
            Self::Events => "Events",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TasksLayout {
    List,
    Board,
}

#[derive(Clone, Debug)]
pub enum OpsEffect {
    Stay,
    Close,
    Refresh,
    DaemonRequest(Box<RequestBody>),
    RunPatternForTask {
        pattern_name: String,
        flow: Box<Flow>,
        task_uid: String,
        goal: String,
    },
    RunAgentForTask {
        role: String,
        task_prompt: String,
    },
    RequestNewRole,
}

#[derive(Clone, Debug)]
enum OpsDialog {
    TaskForm {
        edit_id: Option<String>,
        fields: Vec<FormField>,
        selected: usize,
        error: Option<String>,
    },
    ImportIssue {
        fields: Vec<FormField>,
        selected: usize,
        error: Option<String>,
    },
    ConfirmArchive {
        id: String,
        archived: bool,
        title: String,
    },
    RunWithPattern {
        task_uid: String,
        task_title: String,
        pattern_idx: usize,
        error: Option<String>,
    },
    RunWithAgent {
        task_prompt: String,
        role_idx: usize,
    },
    ConfirmRunControl {
        op: char, // 'p' pause, 'r' resume, 'x' stop
        run_uid: String,
        pattern: String,
    },
    PublishNote {
        topic: String,
        run_uid: Option<String>,
        fields: Vec<FormField>,
        selected: usize,
        error: Option<String>,
    },
    ReplayOffset {
        fields: Vec<FormField>,
        selected: usize,
        error: Option<String>,
    },
    FilterText {
        fields: Vec<FormField>,
        selected: usize,
    },
}

const BOARD_COLS: [(&str, &str); 4] = [
    ("new", "New"),
    ("in_run", "In Run"),
    ("blocked", "Blocked"),
    ("done", "Done"),
];

pub struct OpsStudio {
    pub workspace: WorkspaceId,
    pub config_root: PathBuf,
    pub cwd: PathBuf,
    pub config: Config,
    pub patterns: Vec<ResolvedPattern>,
    pub roles: Vec<String>,
    pub tab: OpsTab,
    // Tasks state
    pub tasks_layout: TasksLayout,
    pub show_archived: bool,
    pub tasks: Vec<Value>,
    pub selected_task: usize,
    pub selected_task_detail: Value,
    pub board_col: usize,
    pub board_row: usize,
    // Runs state
    pub runs: Vec<Value>,
    pub selected_run: usize,
    pub selected_run_detail: Value,
    // Events state
    pub events_run_filter: Option<String>,
    pub topics: Vec<Value>,
    pub selected_topic: usize,
    pub topic_messages: Vec<Value>,
    pub topic_groups: Vec<Value>,
    pub replay_from_offset: Option<u64>,
    pub filter: String,
    pub scroll_y: usize,
    dialog: Option<OpsDialog>,
    pub notice: String,
    last_outer_area: Cell<Rect>,
    last_list_area: Cell<Rect>,
    last_list_offset: Cell<usize>,
    last_detail_area: Cell<Rect>,
    last_board_cols: Cell<[Rect; 4]>,
}

impl OpsStudio {
    pub fn open(
        tab: OpsTab,
        workspace: WorkspaceId,
        config_root: &Path,
        cwd: &Path,
        config: &Config,
    ) -> Self {
        let mut patterns = resolve_all_patterns(config_root, cwd).unwrap_or_default();
        patterns.sort_by_key(|p| (!p.flow.is_event_driven(), p.name.clone()));
        let roles: Vec<String> = config.roles.keys().cloned().collect();
        Self {
            workspace,
            config_root: config_root.to_path_buf(),
            cwd: cwd.to_path_buf(),
            config: config.clone(),
            patterns,
            roles,
            tab,
            tasks_layout: TasksLayout::List,
            show_archived: false,
            tasks: Vec::new(),
            selected_task: 0,
            selected_task_detail: Value::Null,
            board_col: 0,
            board_row: 0,
            runs: Vec::new(),
            selected_run: 0,
            selected_run_detail: Value::Null,
            events_run_filter: None,
            topics: Vec::new(),
            selected_topic: 0,
            topic_messages: Vec::new(),
            topic_groups: Vec::new(),
            replay_from_offset: None,
            filter: String::new(),
            scroll_y: 0,
            dialog: None,
            notice: String::new(),
            last_outer_area: Cell::new(Rect::default()),
            last_list_area: Cell::new(Rect::default()),
            last_list_offset: Cell::new(0),
            last_detail_area: Cell::new(Rect::default()),
            last_board_cols: Cell::new([Rect::default(); 4]),
        }
    }

    pub fn set_tasks(&mut self, tasks: Vec<Value>, detail: Value) {
        self.tasks = tasks;
        self.selected_task = self.selected_task.min(self.tasks.len().saturating_sub(1));
        self.selected_task_detail = detail;
    }

    pub fn set_runs(&mut self, runs: Vec<Value>, detail: Value) {
        self.runs = runs;
        self.selected_run = self.selected_run.min(self.runs.len().saturating_sub(1));
        self.selected_run_detail = detail;
    }

    pub fn set_events(&mut self, topics: Vec<Value>, messages: Vec<Value>, groups: Vec<Value>) {
        self.topics = topics;
        self.selected_topic = self.selected_topic.min(self.topics.len().saturating_sub(1));
        self.topic_messages = messages;
        self.topic_groups = groups;
    }

    pub fn apply_created_role(&mut self, role_name: String, cfg: &Config) {
        self.config = cfg.clone();
        self.roles = cfg.roles.keys().cloned().collect();
        if let Some(OpsDialog::RunWithAgent { role_idx, .. }) = self.dialog.as_mut()
            && let Some(pos) = self.roles.iter().position(|r| r == &role_name)
        {
            *role_idx = pos;
        }
        self.notice = format!("Selected newly created role '{role_name}'");
    }

    pub fn current_task(&self) -> Option<&Value> {
        match self.tasks_layout {
            TasksLayout::List => self.tasks.get(self.selected_task),
            TasksLayout::Board => {
                let state = BOARD_COLS[self.board_col].0;
                let col_tasks: Vec<&Value> = self
                    .tasks
                    .iter()
                    .filter(|t| t["state"].as_str() == Some(state))
                    .collect();
                col_tasks.get(self.board_row).copied()
            }
        }
    }

    pub fn current_run(&self) -> Option<&Value> {
        self.runs.get(self.selected_run)
    }

    pub fn filtered_topics(&self) -> Vec<&Value> {
        let needle = self.filter.trim().to_ascii_lowercase();
        self.topics
            .iter()
            .filter(|t| {
                let run_ok = match &self.events_run_filter {
                    Some(uid) => t["run_uid"].as_str() == Some(uid.as_str()),
                    None => true,
                };
                let txt_ok = needle.is_empty()
                    || t["topic"]
                        .as_str()
                        .unwrap_or("")
                        .to_ascii_lowercase()
                        .contains(&needle);
                run_ok && txt_ok
            })
            .collect()
    }

    pub fn current_topic(&self) -> Option<&Value> {
        let list = self.filtered_topics();
        list.get(self.selected_topic).copied()
    }

    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> OpsEffect {
        if self.dialog.is_some() {
            return OpsEffect::Stay;
        }
        let in_rect = |r: Rect| {
            r.width > 0
                && r.height > 0
                && mouse.column >= r.x
                && mouse.column < r.x.saturating_add(r.width)
                && mouse.row >= r.y
                && mouse.row < r.y.saturating_add(r.height)
        };
        match mouse.kind {
            MouseEventKind::ScrollDown => {
                if in_rect(self.last_detail_area.get()) {
                    self.scroll_y = self.scroll_y.saturating_add(2);
                    return OpsEffect::Stay;
                }
                match self.tab {
                    OpsTab::Tasks => match self.tasks_layout {
                        TasksLayout::List => {
                            if self.selected_task + 1 < self.tasks.len() {
                                self.selected_task += 1;
                                return OpsEffect::Refresh;
                            }
                        }
                        TasksLayout::Board => {
                            let state = BOARD_COLS[self.board_col].0;
                            let count = self
                                .tasks
                                .iter()
                                .filter(|t| t["state"].as_str() == Some(state))
                                .count();
                            if self.board_row + 1 < count {
                                self.board_row += 1;
                            }
                        }
                    },
                    OpsTab::Runs => {
                        if self.selected_run + 1 < self.runs.len() {
                            self.selected_run += 1;
                            self.scroll_y = 0;
                            return OpsEffect::Refresh;
                        }
                    }
                    OpsTab::Events => {
                        if self.selected_topic + 1 < self.filtered_topics().len() {
                            self.selected_topic += 1;
                            self.scroll_y = 0;
                            return OpsEffect::Refresh;
                        }
                    }
                }
            }
            MouseEventKind::ScrollUp => {
                if in_rect(self.last_detail_area.get()) {
                    self.scroll_y = self.scroll_y.saturating_sub(2);
                    return OpsEffect::Stay;
                }
                match self.tab {
                    OpsTab::Tasks => match self.tasks_layout {
                        TasksLayout::List => {
                            if self.selected_task > 0 {
                                self.selected_task -= 1;
                                return OpsEffect::Refresh;
                            }
                        }
                        TasksLayout::Board => {
                            self.board_row = self.board_row.saturating_sub(1);
                        }
                    },
                    OpsTab::Runs => {
                        if self.selected_run > 0 {
                            self.selected_run -= 1;
                            self.scroll_y = 0;
                            return OpsEffect::Refresh;
                        }
                    }
                    OpsTab::Events => {
                        if self.selected_topic > 0 {
                            self.selected_topic -= 1;
                            self.scroll_y = 0;
                            return OpsEffect::Refresh;
                        }
                    }
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let outer = self.last_outer_area.get();
                // Top border tab selector (`1:Tasks 2:Runs 3:Events | Esc:close`).
                if outer.width > 0 && mouse.row == outer.y {
                    let title = format!(
                        " Poimen Ops [{}] ({}) | 1:Tasks 2:Runs 3:Events | Esc:close ",
                        self.tab.label(),
                        self.workspace
                    );
                    let rel_x = usize::from(mouse.column.saturating_sub(outer.x.saturating_add(1)));
                    let hits: [(&str, Option<OpsTab>); 4] = [
                        ("1:Tasks", Some(OpsTab::Tasks)),
                        ("2:Runs", Some(OpsTab::Runs)),
                        ("3:Events", Some(OpsTab::Events)),
                        ("Esc:close", None),
                    ];
                    for (needle, target) in hits {
                        if let Some(pos) = title.find(needle)
                            && rel_x >= pos
                            && rel_x < pos + needle.len()
                        {
                            return match target {
                                Some(tab) => {
                                    self.tab = tab;
                                    self.scroll_y = 0;
                                    OpsEffect::Refresh
                                }
                                None => OpsEffect::Close,
                            };
                        }
                    }
                }
                if self.tab == OpsTab::Tasks && self.tasks_layout == TasksLayout::Board {
                    let cols = self.last_board_cols.get();
                    for (ci, col_rect) in cols.iter().enumerate() {
                        if in_rect(*col_rect) {
                            self.board_col = ci;
                            let state = BOARD_COLS[ci].0;
                            let count = self
                                .tasks
                                .iter()
                                .filter(|t| t["state"].as_str() == Some(state))
                                .count();
                            let row = (mouse.row - col_rect.y) as usize;
                            self.board_row = row.min(count.saturating_sub(1));
                            return OpsEffect::Refresh;
                        }
                    }
                    return OpsEffect::Stay;
                }
                let list = self.last_list_area.get();
                if in_rect(list) {
                    let idx = self.last_list_offset.get() + (mouse.row - list.y) as usize;
                    match self.tab {
                        OpsTab::Tasks if idx < self.tasks.len() => {
                            self.selected_task = idx;
                            return OpsEffect::Refresh;
                        }
                        OpsTab::Runs if idx < self.runs.len() => {
                            self.selected_run = idx;
                            self.scroll_y = 0;
                            return OpsEffect::Refresh;
                        }
                        OpsTab::Events if idx < self.filtered_topics().len() => {
                            self.selected_topic = idx;
                            self.scroll_y = 0;
                            return OpsEffect::Refresh;
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        OpsEffect::Stay
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> OpsEffect {
        if key.kind == KeyEventKind::Release {
            return OpsEffect::Stay;
        }
        self.notice.clear();

        if self.dialog.is_some() {
            return self.handle_dialog_key(key);
        }

        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return OpsEffect::Close,
            KeyCode::Char('1') => {
                self.tab = OpsTab::Tasks;
                self.scroll_y = 0;
                return OpsEffect::Refresh;
            }
            KeyCode::Char('2') => {
                self.tab = OpsTab::Runs;
                self.scroll_y = 0;
                return OpsEffect::Refresh;
            }
            KeyCode::Char('3') => {
                self.tab = OpsTab::Events;
                self.scroll_y = 0;
                return OpsEffect::Refresh;
            }
            KeyCode::Char('u') => return OpsEffect::Refresh,
            KeyCode::PageDown | KeyCode::Char('J') => {
                self.scroll_y = self.scroll_y.saturating_add(5);
                return OpsEffect::Stay;
            }
            KeyCode::PageUp | KeyCode::Char('K') => {
                self.scroll_y = self.scroll_y.saturating_sub(5);
                return OpsEffect::Stay;
            }
            _ => {}
        }

        match self.tab {
            OpsTab::Tasks => self.handle_tasks_key(key),
            OpsTab::Runs => self.handle_runs_key(key),
            OpsTab::Events => self.handle_events_key(key),
        }
    }

    fn handle_tasks_key(&mut self, key: KeyEvent) -> OpsEffect {
        match key.code {
            KeyCode::Char('b') => {
                self.tasks_layout = match self.tasks_layout {
                    TasksLayout::List => TasksLayout::Board,
                    TasksLayout::Board => TasksLayout::List,
                };
                self.board_row = 0;
            }
            KeyCode::Char('x') => {
                self.show_archived = !self.show_archived;
                return OpsEffect::Refresh;
            }
            KeyCode::Left | KeyCode::Char('h') if self.tasks_layout == TasksLayout::Board => {
                self.board_col = (self.board_col + BOARD_COLS.len() - 1) % BOARD_COLS.len();
                self.board_row = 0;
            }
            KeyCode::Right | KeyCode::Char('l') if self.tasks_layout == TasksLayout::Board => {
                self.board_col = (self.board_col + 1) % BOARD_COLS.len();
                self.board_row = 0;
            }
            KeyCode::Down | KeyCode::Char('j') => match self.tasks_layout {
                TasksLayout::List => {
                    if self.selected_task + 1 < self.tasks.len() {
                        self.selected_task += 1;
                        return OpsEffect::Refresh;
                    }
                }
                TasksLayout::Board => {
                    let st = BOARD_COLS[self.board_col].0;
                    let cnt = self
                        .tasks
                        .iter()
                        .filter(|t| t["state"].as_str() == Some(st))
                        .count();
                    if self.board_row + 1 < cnt {
                        self.board_row += 1;
                    }
                }
            },
            KeyCode::Up | KeyCode::Char('k') => match self.tasks_layout {
                TasksLayout::List => {
                    if self.selected_task > 0 {
                        self.selected_task -= 1;
                        return OpsEffect::Refresh;
                    }
                }
                TasksLayout::Board => {
                    self.board_row = self.board_row.saturating_sub(1);
                }
            },
            KeyCode::Char('n') => {
                self.dialog = Some(OpsDialog::TaskForm {
                    edit_id: None,
                    fields: vec![
                        FormField::text("Title", "", "Short task title"),
                        FormField::text("Spec", "", "Task specification"),
                        FormField::text("Criteria", "", "Comma-separated acceptance criteria"),
                        FormField::text("Subtasks", "", "Comma-separated subtasks"),
                    ],
                    selected: 0,
                    error: None,
                });
            }
            KeyCode::Char('e') | KeyCode::Enter => {
                let src = if !self.selected_task_detail.is_null()
                    && self.tasks_layout == TasksLayout::List
                {
                    Some(self.selected_task_detail.clone())
                } else {
                    self.current_task().cloned()
                };
                if let Some(t) = src {
                    let id = t["id"].to_string();
                    let criteria_str = t["criteria"]
                        .as_array()
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|c| c["text"].as_str())
                                .collect::<Vec<_>>()
                                .join(", ")
                        })
                        .unwrap_or_default();
                    self.dialog = Some(OpsDialog::TaskForm {
                        edit_id: Some(id),
                        fields: vec![
                            FormField::text(
                                "Title",
                                t["title"].as_str().unwrap_or(""),
                                "Task title",
                            ),
                            FormField::text("Spec", t["spec"].as_str().unwrap_or(""), "Spec"),
                            FormField::text(
                                "Criteria",
                                criteria_str,
                                "Comma-separated acceptance criteria",
                            ),
                            FormField::choice(
                                "State",
                                t["state"].as_str().unwrap_or("new"),
                                vec![
                                    "new".into(),
                                    "in_run".into(),
                                    "blocked".into(),
                                    "done".into(),
                                    "cancelled".into(),
                                ],
                                "←/→ cycle state",
                            ),
                        ],
                        selected: 0,
                        error: None,
                    });
                }
            }
            KeyCode::Char('i') => {
                self.dialog = Some(OpsDialog::ImportIssue {
                    fields: vec![FormField::text(
                        "Issue URL",
                        "",
                        "https://github.com/owner/repo/issues/N (treated as untrusted data)",
                    )],
                    selected: 0,
                    error: None,
                });
            }
            KeyCode::Char('a') => {
                if let Some(t) = self.current_task().cloned() {
                    let archived = t["state"].as_str() == Some("archived");
                    self.dialog = Some(OpsDialog::ConfirmArchive {
                        id: t["id"].to_string(),
                        archived: !archived,
                        title: t["title"].as_str().unwrap_or("").to_owned(),
                    });
                }
            }
            KeyCode::Char('p') => {
                if let Some(t) = self.current_task().cloned() {
                    let uid = t["uid"]
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| t["id"].to_string());
                    let title = t["title"].as_str().unwrap_or("").to_owned();
                    self.dialog = Some(OpsDialog::RunWithPattern {
                        task_uid: uid,
                        task_title: title,
                        pattern_idx: 0,
                        error: None,
                    });
                }
            }
            KeyCode::Char('s') => {
                if let Some(t) = self.current_task().cloned() {
                    let title = t["title"].as_str().unwrap_or("");
                    let spec = t["spec"].as_str().unwrap_or("");
                    let prompt = if spec.is_empty() {
                        format!("Task #{}: {title}", t["id"])
                    } else {
                        format!("Task #{}: {title}\n\n{spec}", t["id"])
                    };
                    self.dialog = Some(OpsDialog::RunWithAgent {
                        task_prompt: prompt,
                        role_idx: 0,
                    });
                }
            }
            _ => {}
        }
        OpsEffect::Stay
    }

    fn handle_runs_key(&mut self, key: KeyEvent) -> OpsEffect {
        match key.code {
            KeyCode::Down | KeyCode::Char('j') => {
                if self.selected_run + 1 < self.runs.len() {
                    self.selected_run += 1;
                    self.scroll_y = 0;
                    return OpsEffect::Refresh;
                }
            }
            KeyCode::Up | KeyCode::Char('k') => {
                if self.selected_run > 0 {
                    self.selected_run -= 1;
                    self.scroll_y = 0;
                    return OpsEffect::Refresh;
                }
            }
            KeyCode::Char(op @ ('p' | 'r' | 'x')) => {
                if let Some(run) = self.current_run().cloned() {
                    let run_uid = run["run_uid"].as_str().unwrap_or("").to_owned();
                    let pattern = run["pattern_name"]
                        .as_str()
                        .or_else(|| run["pattern"].as_str())
                        .unwrap_or("")
                        .to_owned();
                    if !run_uid.is_empty() {
                        self.dialog = Some(OpsDialog::ConfirmRunControl {
                            op,
                            run_uid,
                            pattern,
                        });
                    }
                }
            }
            KeyCode::Enter | KeyCode::Char('e') => {
                if let Some(run) = self.current_run()
                    && let Some(uid) = run["run_uid"].as_str()
                {
                    self.events_run_filter = Some(uid.to_owned());
                    self.selected_topic = 0;
                    self.tab = OpsTab::Events;
                    return OpsEffect::Refresh;
                }
            }
            _ => {}
        }
        OpsEffect::Stay
    }

    fn handle_events_key(&mut self, key: KeyEvent) -> OpsEffect {
        let len = self.filtered_topics().len();
        match key.code {
            KeyCode::Down | KeyCode::Char('j') => {
                if self.selected_topic + 1 < len {
                    self.selected_topic += 1;
                    self.scroll_y = 0;
                    return OpsEffect::Refresh;
                }
            }
            KeyCode::Up | KeyCode::Char('k') => {
                if self.selected_topic > 0 {
                    self.selected_topic -= 1;
                    self.scroll_y = 0;
                    return OpsEffect::Refresh;
                }
            }
            KeyCode::Char('/') => {
                self.dialog = Some(OpsDialog::FilterText {
                    fields: vec![FormField::text(
                        "Filter",
                        self.filter.clone(),
                        "Filter topics & messages (blank clears)",
                    )],
                    selected: 0,
                });
            }
            KeyCode::Char('c') => {
                self.events_run_filter = None;
                self.filter.clear();
                self.replay_from_offset = None;
                return OpsEffect::Refresh;
            }
            KeyCode::Char('R') => {
                self.dialog = Some(OpsDialog::ReplayOffset {
                    fields: vec![FormField::text(
                        "From offset",
                        self.replay_from_offset
                            .map(|o| o.to_string())
                            .unwrap_or_default(),
                        "Offset >= 1 for replay, or blank for live tail",
                    )],
                    selected: 0,
                    error: None,
                });
            }
            KeyCode::Char('n') | KeyCode::Char('s') => {
                if let Some(t) = self.current_topic().cloned() {
                    let topic = t["topic"].as_str().unwrap_or("").to_owned();
                    let run_uid = t["run_uid"].as_str().map(str::to_owned);
                    self.dialog = Some(OpsDialog::PublishNote {
                        topic,
                        run_uid,
                        fields: vec![
                            FormField::text("Note", "", "Message payload to publish"),
                            FormField::text("Key", "", "Optional partition routing key"),
                        ],
                        selected: 0,
                        error: None,
                    });
                }
            }
            _ => {}
        }
        OpsEffect::Stay
    }

    fn handle_dialog_key(&mut self, key: KeyEvent) -> OpsEffect {
        let Some(mut dialog) = self.dialog.take() else {
            return OpsEffect::Stay;
        };
        match &mut dialog {
            OpsDialog::TaskForm {
                edit_id,
                fields,
                selected,
                error,
            } => {
                let mut tmp = StudioForm {
                    kind: FormKind::Filter,
                    title: String::new(),
                    fields: fields.clone(),
                    selected: *selected,
                    error: error.clone(),
                    confirm_prompt: None,
                };
                let act = tmp.handle_key(key);
                *fields = tmp.fields;
                *selected = tmp.selected;
                *error = None;
                match act {
                    FormAction::Cancel => return OpsEffect::Stay,
                    FormAction::Submit => {
                        let title = fields[0].value.trim().to_owned();
                        if title.is_empty() {
                            *error = Some("Title is required".into());
                            self.dialog = Some(dialog);
                            return OpsEffect::Stay;
                        }
                        let spec = fields[1].value.clone();
                        let criteria: Vec<String> = fields[2]
                            .value
                            .split(',')
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                            .collect();
                        let action = match edit_id {
                            Some(id) => TaskAction::Edit {
                                id: id.clone(),
                                title: Some(title),
                                spec: Some(spec),
                                criteria: Some(criteria),
                                check_criteria: Vec::new(),
                                uncheck_criteria: Vec::new(),
                                add_subtasks: Vec::new(),
                                toggle_subtasks: Vec::new(),
                                remove_subtasks: Vec::new(),
                                state: Some(fields[3].value.clone()),
                                reason: None,
                                link_threads: Vec::new(),
                                link_prs: Vec::new(),
                            },
                            None => {
                                let subtasks: Vec<String> = fields[3]
                                    .value
                                    .split(',')
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_owned)
                                    .collect();
                                TaskAction::Create {
                                    title,
                                    spec,
                                    criteria,
                                    subtasks,
                                    thread_uids: Vec::new(),
                                    pr_links: Vec::new(),
                                }
                            }
                        };
                        return OpsEffect::DaemonRequest(Box::new(RequestBody::Backlog {
                            workspace: self.workspace,
                            action: Box::new(action),
                        }));
                    }
                    _ => self.dialog = Some(dialog),
                }
            }
            OpsDialog::ImportIssue {
                fields,
                selected,
                error,
            } => {
                let mut tmp = StudioForm {
                    kind: FormKind::Filter,
                    title: String::new(),
                    fields: fields.clone(),
                    selected: *selected,
                    error: error.clone(),
                    confirm_prompt: None,
                };
                let act = tmp.handle_key(key);
                *fields = tmp.fields;
                *selected = tmp.selected;
                *error = None;
                match act {
                    FormAction::Cancel => return OpsEffect::Stay,
                    FormAction::Submit => {
                        let url = fields[0].value.trim().to_owned();
                        if url.is_empty() {
                            *error = Some("GitHub issue URL required".into());
                            self.dialog = Some(dialog);
                            return OpsEffect::Stay;
                        }
                        return OpsEffect::DaemonRequest(Box::new(RequestBody::Backlog {
                            workspace: self.workspace,
                            action: Box::new(TaskAction::Import { issue_url: url }),
                        }));
                    }
                    _ => self.dialog = Some(dialog),
                }
            }
            OpsDialog::ConfirmArchive { id, archived, .. } => match key.code {
                KeyCode::Enter | KeyCode::Char('y') | KeyCode::Char('Y') => {
                    return OpsEffect::DaemonRequest(Box::new(RequestBody::Backlog {
                        workspace: self.workspace,
                        action: Box::new(TaskAction::Archive {
                            id: id.clone(),
                            archived: *archived,
                        }),
                    }));
                }
                KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => return OpsEffect::Stay,
                _ => self.dialog = Some(dialog),
            },
            OpsDialog::RunWithPattern {
                task_uid,
                task_title,
                pattern_idx,
                error,
            } => {
                let event_pats: Vec<&ResolvedPattern> = self
                    .patterns
                    .iter()
                    .filter(|p| p.flow.is_event_driven())
                    .collect();
                match key.code {
                    KeyCode::Esc => return OpsEffect::Stay,
                    KeyCode::Left | KeyCode::Char('h') | KeyCode::Up | KeyCode::Char('k') => {
                        if !event_pats.is_empty() {
                            *pattern_idx = (*pattern_idx + event_pats.len() - 1) % event_pats.len();
                        }
                        self.dialog = Some(dialog);
                    }
                    KeyCode::Right | KeyCode::Char('l') | KeyCode::Down | KeyCode::Char('j') => {
                        if !event_pats.is_empty() {
                            *pattern_idx = (*pattern_idx + 1) % event_pats.len();
                        }
                        self.dialog = Some(dialog);
                    }
                    KeyCode::Enter => {
                        if let Some(p) = event_pats.get(*pattern_idx) {
                            return OpsEffect::RunPatternForTask {
                                pattern_name: p.name.clone(),
                                flow: Box::new(p.flow.clone()),
                                task_uid: task_uid.clone(),
                                goal: task_title.clone(),
                            };
                        } else {
                            *error = Some("No event patterns available".into());
                            self.dialog = Some(dialog);
                        }
                    }
                    _ => self.dialog = Some(dialog),
                }
            }
            OpsDialog::RunWithAgent {
                task_prompt,
                role_idx,
            } => {
                let total = self.roles.len() + 1; // last is `+ nuevo rol…`
                match key.code {
                    KeyCode::Esc => return OpsEffect::Stay,
                    KeyCode::Left | KeyCode::Char('h') | KeyCode::Up | KeyCode::Char('k') => {
                        *role_idx = (*role_idx + total - 1) % total;
                        self.dialog = Some(dialog);
                    }
                    KeyCode::Right | KeyCode::Char('l') | KeyCode::Down | KeyCode::Char('j') => {
                        *role_idx = (*role_idx + 1) % total;
                        self.dialog = Some(dialog);
                    }
                    KeyCode::Enter => {
                        if *role_idx == self.roles.len() {
                            self.dialog = Some(dialog);
                            return OpsEffect::RequestNewRole;
                        }
                        return OpsEffect::RunAgentForTask {
                            role: self.roles[*role_idx].clone(),
                            task_prompt: task_prompt.clone(),
                        };
                    }
                    _ => self.dialog = Some(dialog),
                }
            }
            OpsDialog::ConfirmRunControl { op, run_uid, .. } => match key.code {
                KeyCode::Enter | KeyCode::Char('y') | KeyCode::Char('Y') => {
                    let action = match *op {
                        'p' => EventRunAction::Pause {
                            workspace: self.workspace,
                            run_uid: run_uid.clone(),
                        },
                        'r' => EventRunAction::Resume {
                            workspace: self.workspace,
                            run_uid: run_uid.clone(),
                        },
                        _ => EventRunAction::Stop {
                            workspace: self.workspace,
                            run_uid: run_uid.clone(),
                        },
                    };
                    return OpsEffect::DaemonRequest(Box::new(RequestBody::EventRun { action }));
                }
                KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => return OpsEffect::Stay,
                _ => self.dialog = Some(dialog),
            },
            OpsDialog::PublishNote {
                topic,
                run_uid,
                fields,
                selected,
                error,
            } => {
                let mut tmp = StudioForm {
                    kind: FormKind::Filter,
                    title: String::new(),
                    fields: fields.clone(),
                    selected: *selected,
                    error: error.clone(),
                    confirm_prompt: None,
                };
                let act = tmp.handle_key(key);
                *fields = tmp.fields;
                *selected = tmp.selected;
                *error = None;
                match act {
                    FormAction::Cancel => return OpsEffect::Stay,
                    FormAction::Submit => {
                        let payload = fields[0].value.trim().to_owned();
                        if payload.is_empty() {
                            *error = Some("Note payload required".into());
                            self.dialog = Some(dialog);
                            return OpsEffect::Stay;
                        }
                        let key_opt = (!fields[1].value.trim().is_empty())
                            .then(|| fields[1].value.trim().to_owned());
                        return OpsEffect::DaemonRequest(Box::new(RequestBody::Topic {
                            action: TopicAction::Publish {
                                workspace: self.workspace,
                                topic: topic.clone(),
                                run_uid: run_uid.clone(),
                                sender: Some("operator".into()),
                                key: key_opt,
                                payload,
                                message_uid: None,
                            },
                        }));
                    }
                    _ => self.dialog = Some(dialog),
                }
            }
            OpsDialog::ReplayOffset {
                fields,
                selected,
                error,
            } => {
                let mut tmp = StudioForm {
                    kind: FormKind::Filter,
                    title: String::new(),
                    fields: fields.clone(),
                    selected: *selected,
                    error: error.clone(),
                    confirm_prompt: None,
                };
                let act = tmp.handle_key(key);
                *fields = tmp.fields;
                *selected = tmp.selected;
                *error = None;
                match act {
                    FormAction::Cancel => return OpsEffect::Stay,
                    FormAction::Submit => {
                        let raw = fields[0].value.trim();
                        if raw.is_empty() {
                            self.replay_from_offset = None;
                            self.notice = "Switched to live tail".into();
                            return OpsEffect::Refresh;
                        }
                        match raw.parse::<u64>() {
                            Ok(off) => {
                                self.replay_from_offset = Some(off);
                                self.notice = format!("Replaying from offset {off}");
                                return OpsEffect::Refresh;
                            }
                            Err(_) => {
                                *error = Some("Expected non-negative integer offset".into());
                                self.dialog = Some(dialog);
                            }
                        }
                    }
                    _ => self.dialog = Some(dialog),
                }
            }
            OpsDialog::FilterText { fields, selected } => {
                let mut tmp = StudioForm {
                    kind: FormKind::Filter,
                    title: String::new(),
                    fields: fields.clone(),
                    selected: *selected,
                    error: None,
                    confirm_prompt: None,
                };
                let act = tmp.handle_key(key);
                *fields = tmp.fields;
                *selected = tmp.selected;
                match act {
                    FormAction::Cancel => return OpsEffect::Stay,
                    FormAction::Submit => {
                        self.filter = fields[0].value.trim().to_owned();
                        self.selected_topic = 0;
                        return OpsEffect::Refresh;
                    }
                    _ => self.dialog = Some(dialog),
                }
            }
        }
        OpsEffect::Stay
    }

    pub fn render(&self, frame: &mut Frame<'_>, area: Rect, ascii: bool) {
        self.last_outer_area.set(area);
        self.last_list_area.set(Rect::default());
        self.last_detail_area.set(Rect::default());
        self.last_board_cols.set([Rect::default(); 4]);
        let sel_style = if ascii {
            Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED)
        } else {
            Style::default()
                .bg(Color::Blue)
                .fg(Color::White)
                .add_modifier(Modifier::BOLD)
        };
        let outer = Block::default()
            .borders(Borders::ALL)
            .border_set(box_border(ascii))
            .title(format!(
                " Poimen Ops [{}] ({}) | 1:Tasks 2:Runs 3:Events | Esc:close ",
                self.tab.label(),
                self.workspace
            ));
        let inner = outer.inner(area);
        frame.render_widget(Clear, area);
        frame.render_widget(outer, area);

        if inner.height < 6 || inner.width < 30 {
            return;
        }
        let vert = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(4), Constraint::Length(2)])
            .split(inner);

        match self.tab {
            OpsTab::Tasks => self.render_tasks(frame, vert[0], ascii, sel_style),
            OpsTab::Runs => self.render_runs(frame, vert[0], ascii, sel_style),
            OpsTab::Events => self.render_events(frame, vert[0], ascii, sel_style),
        }

        let keys = match self.tab {
            OpsTab::Tasks => {
                "b:board/list n:new e:edit i:import a:archive p:run-pattern s:run-agent x:archived"
            }
            OpsTab::Runs => "j/k:select p:pause r:resume x:stop e/Enter:events u:refresh",
            OpsTab::Events => {
                "j/k:topic /:filter R:replay n/s:publish-note c:clear-filter u:refresh"
            }
        };
        let note = if self.notice.is_empty() {
            Line::from("Ready")
        } else {
            Line::from(self.notice.as_str())
        };
        frame.render_widget(Paragraph::new(vec![note, Line::from(keys)]), vert[1]);

        if let Some(dialog) = &self.dialog {
            self.render_dialog(frame, area, dialog, ascii, sel_style);
        }
    }

    fn render_tasks(&self, frame: &mut Frame<'_>, area: Rect, ascii: bool, sel_style: Style) {
        if self.tasks_layout == TasksLayout::Board {
            let cols = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([
                    Constraint::Percentage(25),
                    Constraint::Percentage(25),
                    Constraint::Percentage(25),
                    Constraint::Percentage(25),
                ])
                .split(area);
            let mut board_rects = [Rect::default(); 4];
            for (ci, (state_key, label)) in BOARD_COLS.iter().enumerate() {
                let is_col = ci == self.board_col;
                let col_tasks: Vec<&Value> = self
                    .tasks
                    .iter()
                    .filter(|t| t["state"].as_str() == Some(*state_key))
                    .collect();
                let block = Block::default()
                    .borders(Borders::ALL)
                    .border_set(box_border(ascii))
                    .title(format!(
                        " {} ({}){} ",
                        label,
                        col_tasks.len(),
                        if is_col { "*" } else { "" }
                    ));
                let inner = block.inner(cols[ci]);
                board_rects[ci] = inner;
                frame.render_widget(block, cols[ci]);

                let mut lines = Vec::new();
                for (ri, t) in col_tasks.iter().enumerate() {
                    let is_sel = is_col && ri == self.board_row;
                    let mark = if is_sel { ">" } else { " " };
                    let card = format!("{mark}#{} {}", t["id"], t["title"].as_str().unwrap_or(""));
                    lines.push(Line::from(Span::styled(
                        card,
                        if is_sel { sel_style } else { Style::default() },
                    )));
                }
                if lines.is_empty() {
                    lines.push(Line::from(" (empty)"));
                }
                frame.render_widget(Paragraph::new(lines), inner);
            }
            self.last_board_cols.set(board_rects);
            return;
        }

        // List + Detail view
        let left_w = if area.width >= 100 { 42 } else { 30 };
        let panes = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Length(left_w), Constraint::Min(25)])
            .split(area);

        let left_block = Block::default()
            .borders(Borders::ALL)
            .border_set(box_border(ascii))
            .title(format!(
                " Backlog ({}){} ",
                self.tasks.len(),
                if self.show_archived { " +arch" } else { "" }
            ));
        let left_inner = left_block.inner(panes[0]);
        frame.render_widget(left_block, panes[0]);

        let vis_h = left_inner.height as usize;
        let off = if self.selected_task >= vis_h && vis_h > 0 {
            self.selected_task + 1 - vis_h
        } else {
            0
        };
        self.last_list_area.set(left_inner);
        self.last_list_offset.set(off);
        let mut rows = Vec::new();
        for (i, t) in self.tasks.iter().enumerate().skip(off).take(vis_h) {
            let is_sel = i == self.selected_task;
            let mark = if is_sel { ">" } else { " " };
            let st = t["state"].as_str().unwrap_or("new");
            let row = format!(
                "{mark}#{} [{}] {}",
                t["id"],
                st,
                t["title"].as_str().unwrap_or("")
            );
            rows.push(Line::from(Span::styled(
                row,
                if is_sel { sel_style } else { Style::default() },
            )));
        }
        if rows.is_empty() {
            rows.push(Line::from(" (no tasks — press 'n' or 'i')"));
        }
        frame.render_widget(Paragraph::new(rows), left_inner);

        let right_block = Block::default()
            .borders(Borders::ALL)
            .border_set(box_border(ascii))
            .title(" Task Detail ");
        let right_inner = right_block.inner(panes[1]);
        self.last_detail_area.set(right_inner);
        frame.render_widget(right_block, panes[1]);

        let detail = if !self.selected_task_detail.is_null() {
            Some(&self.selected_task_detail)
        } else {
            self.current_task()
        };
        let mut lines = Vec::new();
        if let Some(t) = detail {
            lines.push(Line::from(format!(
                "#{} {} [{}]",
                t["id"],
                t["title"].as_str().unwrap_or(""),
                t["state"].as_str().unwrap_or("new")
            )));
            if let Some(r) = t["reason"].as_str() {
                lines.push(Line::from(format!("Reason: {r}")));
            }
            if t["untrusted_source"] == true {
                lines.push(Line::from(format!(
                    "Source: UNTRUSTED external issue ({})",
                    t["issue_url"].as_str().unwrap_or("?")
                )));
            }
            if let Some(spec) = t["spec"].as_str().filter(|s| !s.is_empty()) {
                lines.push(Line::from(format!("Spec: {spec}")));
            }
            if let Some(crit) = t["criteria"].as_array().filter(|a| !a.is_empty()) {
                lines.push(Line::from("Criteria:"));
                for c in crit {
                    let chk = if c["checked"] == true { "[x]" } else { "[ ]" };
                    lines.push(Line::from(format!(
                        "  {chk} {}",
                        c["text"].as_str().unwrap_or("")
                    )));
                }
            }
            if let Some(subs) = t["subtasks"].as_array().filter(|a| !a.is_empty()) {
                lines.push(Line::from("Subtasks:"));
                for s in subs {
                    let chk = if s["done"] == true { "[x]" } else { "[ ]" };
                    lines.push(Line::from(format!(
                        "  {chk} {}",
                        s["title"].as_str().unwrap_or("")
                    )));
                }
            }
            if let Some(run_uid) = t["run_uid"].as_str() {
                lines.push(Line::from(format!("Latest run: {run_uid}")));
            }
            if let Some(prs) = t["prs"].as_array().filter(|a| !a.is_empty()) {
                let list: Vec<&str> = prs.iter().filter_map(Value::as_str).collect();
                lines.push(Line::from(format!("PRs: {}", list.join(", "))));
            }
        } else {
            lines.push(Line::from("Select a task or press 'n' to create one."));
        }
        frame.render_widget(
            Paragraph::new(lines).wrap(Wrap { trim: false }),
            right_inner,
        );
    }

    fn render_runs(&self, frame: &mut Frame<'_>, area: Rect, ascii: bool, sel_style: Style) {
        let left_w = if area.width >= 100 { 36 } else { 26 };
        let panes = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Length(left_w), Constraint::Min(30)])
            .split(area);

        let left_block = Block::default()
            .borders(Borders::ALL)
            .border_set(box_border(ascii))
            .title(format!(" Runs ({}) ", self.runs.len()));
        let left_inner = left_block.inner(panes[0]);
        self.last_list_area.set(left_inner);
        self.last_list_offset.set(0);
        frame.render_widget(left_block, panes[0]);

        let mut rows = Vec::new();
        for (i, r) in self.runs.iter().enumerate() {
            let is_sel = i == self.selected_run;
            let mark = if is_sel { ">" } else { " " };
            let pat = r["pattern_name"]
                .as_str()
                .or_else(|| r["pattern"].as_str())
                .unwrap_or("?");
            let st = r["state"].as_str().unwrap_or("?");
            rows.push(Line::from(Span::styled(
                format!("{mark}[{st}] {pat}"),
                if is_sel { sel_style } else { Style::default() },
            )));
        }
        if rows.is_empty() {
            rows.push(Line::from(" (no pattern runs)"));
        }
        frame.render_widget(Paragraph::new(rows), left_inner);

        let right_block = Block::default()
            .borders(Borders::ALL)
            .border_set(box_border(ascii))
            .title(" Live Run Diagram & Node States ");
        let right_inner = right_block.inner(panes[1]);
        self.last_detail_area.set(right_inner);
        frame.render_widget(right_block, panes[1]);

        let detail = if !self.selected_run_detail.is_null() {
            Some(&self.selected_run_detail)
        } else {
            self.current_run()
        };
        let mut lines = Vec::new();
        if let Some(d) = detail {
            let pat = d["pattern"]
                .as_str()
                .or_else(|| d["pattern_name"].as_str())
                .unwrap_or("?");
            let st = d["state"].as_str().unwrap_or("?");
            let uid = d["run_uid"].as_str().unwrap_or("?");
            lines.push(Line::from(format!(
                "Run: {uid} | Pattern: {pat} | State: {st}"
            )));
            if let Some(reason) = d["reason"].as_str().filter(|s| !s.is_empty()) {
                lines.push(Line::from(format!("Reason: {reason}")));
            }
            // Build per-node live status map from agents array.
            let mut node_states = BTreeMap::new();
            if let Some(agents) = d["agents"].as_array() {
                for a in agents {
                    if let Some(nid) = a["node_id"].as_str() {
                        let status = if a["blocked_reason"].as_str().is_some() {
                            "blocked"
                        } else {
                            st
                        };
                        node_states.insert(nid.to_owned(), status.to_owned());
                    }
                }
            }
            // Render the real pattern diagram with live node status badges!
            if let Some(resolved) = self.patterns.iter().find(|p| p.name == pat) {
                let diag = render_diagram(
                    &resolved.flow,
                    0,
                    None,
                    right_inner.width as usize,
                    ascii,
                    &node_states,
                );
                for dl in diag.lines {
                    lines.push(Line::from(dl));
                }
            }
            if let Some(agents) = d["agents"].as_array() {
                lines.push(Line::from("Agents:"));
                for a in agents {
                    let blk = a["blocked_reason"]
                        .as_str()
                        .map(|r| format!(" BLOCKED: {r}"))
                        .unwrap_or_default();
                    lines.push(Line::from(format!(
                        "  {} [{}] group={} pane={}{blk}",
                        a["node_id"].as_str().unwrap_or("?"),
                        a["role"].as_str().unwrap_or("?"),
                        a["consumer_group"].as_str().unwrap_or("?"),
                        a["pane"].as_str().unwrap_or("?"),
                    )));
                }
            }
        } else {
            lines.push(Line::from("No event run selected."));
        }
        let visible: Vec<Line<'_>> = lines.into_iter().skip(self.scroll_y).collect();
        frame.render_widget(Paragraph::new(visible), right_inner);
    }

    fn render_events(&self, frame: &mut Frame<'_>, area: Rect, ascii: bool, sel_style: Style) {
        let left_w = if area.width >= 100 { 34 } else { 24 };
        let panes = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Length(left_w), Constraint::Min(30)])
            .split(area);

        let topics = self.filtered_topics();
        let left_block = Block::default()
            .borders(Borders::ALL)
            .border_set(box_border(ascii))
            .title(format!(
                " Topics ({}){} ",
                topics.len(),
                if self.filter.is_empty() {
                    String::new()
                } else {
                    format!(" [/{}]", self.filter)
                }
            ));
        let left_inner = left_block.inner(panes[0]);
        self.last_list_area.set(left_inner);
        self.last_list_offset.set(0);
        frame.render_widget(left_block, panes[0]);

        let mut rows = Vec::new();
        for (i, t) in topics.iter().enumerate() {
            let is_sel = i == self.selected_topic;
            let mark = if is_sel { ">" } else { " " };
            let name = t["topic"].as_str().unwrap_or("?");
            let count = t["messages_count"].as_u64().unwrap_or(0);
            let parts = t["partition_count"].as_u64().unwrap_or(1);
            rows.push(Line::from(Span::styled(
                format!("{mark}#{name} p:{parts} ({count})"),
                if is_sel { sel_style } else { Style::default() },
            )));
        }
        if rows.is_empty() {
            rows.push(Line::from(" (no topics)"));
        }
        frame.render_widget(Paragraph::new(rows), left_inner);

        let mode = match self.replay_from_offset {
            Some(off) => format!("REPLAY from offset {off}"),
            None => "LIVE".into(),
        };
        let right_block = Block::default()
            .borders(Borders::ALL)
            .border_set(box_border(ascii))
            .title(format!(" Events [{mode}] & Group Lag "));
        let right_inner = right_block.inner(panes[1]);
        self.last_detail_area.set(right_inner);
        frame.render_widget(right_block, panes[1]);

        let mut lines = Vec::new();
        lines.push(Line::from("Consumer Groups (lag):"));
        if self.topic_groups.is_empty() {
            lines.push(Line::from("  (no subscribed groups)"));
        } else {
            for g in &self.topic_groups {
                lines.push(Line::from(format!(
                    "  group={} lag={} members={}",
                    g["consumer_group"].as_str().unwrap_or("?"),
                    g["total_lag"].as_u64().unwrap_or(0),
                    g["members"].as_array().map(|a| a.len()).unwrap_or(0),
                )));
            }
        }
        lines.push(Line::from("--- Messages ---"));
        let needle = self.filter.trim().to_ascii_lowercase();
        let mut shown = 0usize;
        for m in &self.topic_messages {
            let payload = m["payload"].as_str().unwrap_or("");
            let sender = m["sender"].as_str().unwrap_or("?");
            if !needle.is_empty()
                && !payload.to_ascii_lowercase().contains(&needle)
                && !sender.to_ascii_lowercase().contains(&needle)
            {
                continue;
            }
            lines.push(Line::from(format!(
                "  p:{} #{} [{}] {}",
                m["partition"].as_u64().unwrap_or(0),
                m["offset"].as_u64().unwrap_or(0),
                sender,
                payload
            )));
            shown += 1;
        }
        if shown == 0 {
            lines.push(Line::from("  (no matching messages)"));
        }
        let visible: Vec<Line<'_>> = lines.into_iter().skip(self.scroll_y).collect();
        frame.render_widget(
            Paragraph::new(visible).wrap(Wrap { trim: false }),
            right_inner,
        );
    }

    fn render_dialog(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        dialog: &OpsDialog,
        ascii: bool,
        sel_style: Style,
    ) {
        let w = area.width.min(92);
        let h = area.height.min(20);
        let rect = Rect::new(
            area.x + (area.width.saturating_sub(w)) / 2,
            area.y + (area.height.saturating_sub(h)) / 2,
            w,
            h,
        );
        frame.render_widget(Clear, rect);
        let title = match dialog {
            OpsDialog::TaskForm { edit_id: None, .. } => " New Task ",
            OpsDialog::TaskForm {
                edit_id: Some(_), ..
            } => " Edit Task ",
            OpsDialog::ImportIssue { .. } => " Import GitHub Issue (Untrusted) ",
            OpsDialog::ConfirmArchive { archived: true, .. } => " Archive Task ",
            OpsDialog::ConfirmArchive {
                archived: false, ..
            } => " Restore Task ",
            OpsDialog::RunWithPattern { .. } => " Run Task with Pattern (Diagram Preview) ",
            OpsDialog::RunWithAgent { .. } => " Run Task with Single Agent ",
            OpsDialog::ConfirmRunControl { op: 'p', .. } => " Confirm Pause Run ",
            OpsDialog::ConfirmRunControl { op: 'r', .. } => " Confirm Resume Run ",
            OpsDialog::ConfirmRunControl { .. } => " Confirm Stop Run ",
            OpsDialog::PublishNote { .. } => " Publish Note to Topic ",
            OpsDialog::ReplayOffset { .. } => " Replay Topic from Offset ",
            OpsDialog::FilterText { .. } => " Filter Events ",
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .border_set(box_border(ascii))
            .title(title);
        let inner = block.inner(rect);
        frame.render_widget(block, rect);

        let mut lines = Vec::new();
        match dialog {
            OpsDialog::TaskForm {
                fields,
                selected,
                error,
                ..
            }
            | OpsDialog::ImportIssue {
                fields,
                selected,
                error,
            }
            | OpsDialog::PublishNote {
                fields,
                selected,
                error,
                ..
            }
            | OpsDialog::ReplayOffset {
                fields,
                selected,
                error,
            } => {
                for (i, f) in fields.iter().enumerate() {
                    let is_sel = i == *selected;
                    let mark = if is_sel { ">" } else { " " };
                    lines.push(Line::from(Span::styled(
                        format!("{mark} {:<12}: {}", f.label, f.value),
                        if is_sel { sel_style } else { Style::default() },
                    )));
                }
                if let Some(f) = fields.get(*selected) {
                    lines.push(Line::from(format!("Hint: {}", f.hint)));
                }
                if let Some(e) = error {
                    lines.push(Line::from(format!("Error: {e}")));
                }
                lines.push(Line::from("Tab:next Enter:submit Esc:cancel"));
            }
            OpsDialog::FilterText { fields, selected } => {
                for (i, f) in fields.iter().enumerate() {
                    let is_sel = i == *selected;
                    lines.push(Line::from(Span::styled(
                        format!("> {}: {}", f.label, f.value),
                        if is_sel { sel_style } else { Style::default() },
                    )));
                }
                lines.push(Line::from("Enter:apply Esc:cancel"));
            }
            OpsDialog::ConfirmArchive {
                id,
                archived,
                title,
            } => {
                let verb = if *archived { "Archive" } else { "Restore" };
                lines.push(Line::from(format!("{verb} task #{id} '{title}'? [y/N]")));
            }
            OpsDialog::ConfirmRunControl {
                op,
                run_uid,
                pattern,
            } => {
                let verb = match *op {
                    'p' => "Pause",
                    'r' => "Resume",
                    _ => "Stop",
                };
                lines.push(Line::from(format!(
                    "{verb} run '{pattern}' ({run_uid})? [y/N]"
                )));
                lines.push(Line::from("Enter/y: confirm   Esc/n: cancel"));
            }
            OpsDialog::RunWithPattern {
                task_title,
                pattern_idx,
                error,
                ..
            } => {
                let event_pats: Vec<&ResolvedPattern> = self
                    .patterns
                    .iter()
                    .filter(|p| p.flow.is_event_driven())
                    .collect();
                lines.push(Line::from(format!("Task: {task_title}")));
                if let Some(p) = event_pats.get(*pattern_idx) {
                    lines.push(Line::from(Span::styled(
                        format!(
                            "Pattern (h/l): < {} > ({} agents) — Enter to launch",
                            p.name,
                            p.flow.nodes.len()
                        ),
                        sel_style,
                    )));
                    let diag = render_diagram(
                        &p.flow,
                        0,
                        None,
                        inner.width as usize,
                        ascii,
                        &BTreeMap::new(),
                    );
                    for dl in diag
                        .lines
                        .into_iter()
                        .take(inner.height.saturating_sub(4) as usize)
                    {
                        lines.push(Line::from(dl));
                    }
                }
                if let Some(e) = error {
                    lines.push(Line::from(format!("Error: {e}")));
                }
            }
            OpsDialog::RunWithAgent { role_idx, .. } => {
                let label = self.roles.get(*role_idx).cloned().unwrap_or_else(|| {
                    if ascii {
                        "+ nuevo rol...".into()
                    } else {
                        NEW_ROLE_OPTION.into()
                    }
                });
                lines.push(Line::from(Span::styled(
                    format!("Role (h/l): < {label} >"),
                    sel_style,
                )));
                lines.push(Line::from(
                    "Enter: launch agent (or create new role)  Esc: cancel",
                ));
            }
        }
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
    }
}
