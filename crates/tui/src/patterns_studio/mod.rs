//! Shepherd-inspired interactive Patterns Studio for `poimen tui` (#556).
//!
//! Features:
//! - Precedence-ordered gallery (`project > user > built-in`) with pattern guide & filter
//! - Real-pattern box-and-arrow diagram in Unicode and ASCII (topics distinct without color)
//! - `hjkl`/arrow navigation with 80×24 auto-scroll following selection + tree fallback
//! - Direct canvas editing (add/delete agent or topic, connect/disconnect, starter toggle,
//!   coordinator toggle, agent/topic form with `$EDITOR` persona editing)
//! - Create from scratch or template, duplicate, delete, save to project/user showing exact path
//!   (built-ins remain read-only)
//! - Live validation with exact field paths, editable TOML draft, and launch with goal or task.

pub mod diagram;
pub mod draft;
pub mod forms;
mod library;
pub mod proposal;
mod recovery;
mod source;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use diagram::{RenderedDiagram, render_diagram, render_tree};
use forms::{FormAction, FormField, FormKind, NEW_ROLE_OPTION, StudioForm};
use poimen_config::patterns::{
    self, PatternScope, PatternTier, ResolvedPattern, validate_flow_with_config,
};
use poimen_config::{Config, PermissionCeiling};
use poimen_domain::flow::{Diagnostic, Flow, FlowKind, Node, TopicSpec};
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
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
pub enum StudioFocus {
    Gallery,
    Canvas,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CanvasView {
    Diagram,
    Spatial,
    Proposal,
    Tree,
    Guide,
    Toml,
}

impl CanvasView {
    pub fn label(self) -> &'static str {
        match self {
            Self::Diagram => "Diagram",
            Self::Proposal => "Assistant",
            Self::Spatial => "Canvas",
            Self::Tree => "Tree",
            Self::Guide => "Guide",
            Self::Toml => "TOML",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Diagram => Self::Spatial,
            Self::Spatial => Self::Proposal,
            Self::Proposal => Self::Tree,
            Self::Tree => Self::Guide,
            Self::Guide => Self::Toml,
            Self::Toml => Self::Diagram,
        }
    }
}

/// Summary of a workspace backlog task available to run with a pattern.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BacklogTaskChoice {
    pub id: u64,
    pub uid: String,
    pub title: String,
    pub state: String,
}

/// Action returned by the studio to the hosting TUI loop.
#[derive(Clone, Debug)]
pub enum StudioEffect {
    AskAssistant(proposal::AssistantRequest),
    Stay,
    Close,
    /// Suspend TUI, edit `initial` in `$EDITOR`, then call `apply_editor_result`.
    OpenEditor {
        initial: String,
        suffix: &'static str,
    },
    /// Pattern file saved/deleted; host should reload config if needed.
    PatternsChanged,
    /// Launch a Flow v2 event-driven pattern via daemon `EventRunAction::Start`.
    RunEventPattern {
        pattern_name: String,
        flow: Box<Flow>,
        goal: String,
        task_uid: Option<String>,
    },
    /// Launch a classic v1 ordered/DAG pattern.
    RunClassicPattern {
        name: String,
        goal: String,
    },
    /// User picked `+ nuevo rol…` inside a role selector (hook for #557).
    RequestNewRole,
}

struct BindingDialog {
    text: String,
    digest: String,
    launch: BindingLaunch,
    scroll: u16,
}

enum BindingLaunch {
    Event(StudioEffect),
    Saved(PatternTier, poimen_sdk::library::Command),
}

pub struct PatternsStudio {
    pub config_root: PathBuf,
    pub cwd: PathBuf,
    pub config: Config,
    pub patterns: Vec<ResolvedPattern>,
    pub filter: String,
    visible: Vec<usize>,
    pub selected_pattern: usize,
    pub focus: StudioFocus,
    pub view: CanvasView,
    pub selected_node: usize,
    pub connect_source: Option<usize>,
    pub scroll_y: usize,
    pub dirty: bool,
    pub diagnostics: Vec<Diagnostic>,
    pub form: Option<StudioForm>,
    pub editor_field: Option<usize>,
    pub(crate) reviewed_binding: Option<String>,
    binding_dialog: Option<BindingDialog>,
    pub backlog_tasks: Vec<BacklogTaskChoice>,
    pub task_context: Option<BacklogTaskChoice>,
    pub last_used: BTreeMap<String, i64>,
    pub node_states: BTreeMap<String, String>,
    pub notice: String,
    pub draft: Option<draft::Draft>,
    library: Option<library::Library>,
    recovery: Option<recovery::Recovery>,
    checkpoint_due: Option<std::time::Instant>,
    pub future_run: Option<String>,
    run_request: Option<poimen_sdk::control::Uuid>,
    source_editing: bool,
    proposal: proposal::Panel,
    layout: diagram::CanvasLayout,
    viewport: diagram::Viewport,
    port_offset: usize,
}

impl PatternsStudio {
    pub fn open(config_root: &Path, cwd: &Path, config: &Config) -> Result<Self, String> {
        let mut studio = Self::new(config_root, cwd, config);
        studio.reload_patterns(None)?;
        Ok(studio)
    }

    pub fn connected(
        config_root: &Path,
        cwd: &Path,
        config: &Config,
        socket: &Path,
        workspace: String,
    ) -> Result<Self, String> {
        let mut studio = Self::new(config_root, cwd, config);
        studio.attach_library(socket, workspace)?;
        Ok(studio)
    }

    fn new(config_root: &Path, cwd: &Path, config: &Config) -> Self {
        Self {
            config_root: config_root.to_path_buf(),
            cwd: cwd.to_path_buf(),
            config: config.clone(),
            patterns: Vec::new(),
            filter: String::new(),
            visible: Vec::new(),
            selected_pattern: 0,
            focus: StudioFocus::Gallery,
            view: CanvasView::Diagram,
            selected_node: 0,
            connect_source: None,
            scroll_y: 0,
            dirty: false,
            diagnostics: Vec::new(),
            form: None,
            editor_field: None,
            reviewed_binding: None,
            binding_dialog: None,
            backlog_tasks: Vec::new(),
            task_context: None,
            last_used: BTreeMap::new(),
            node_states: BTreeMap::new(),
            notice: String::new(),
            draft: None,
            library: None,
            recovery: None,
            checkpoint_due: None,
            future_run: None,
            run_request: None,
            source_editing: false,
            proposal: Default::default(),
            layout: Default::default(),
            viewport: Default::default(),
            port_offset: 0,
        }
    }

    pub fn for_task(
        &mut self,
        task: Option<BacklogTaskChoice>,
        name: Option<&str>,
    ) -> Result<(), String> {
        if let Some(t) = &task {
            self.set_backlog_tasks(vec![t.clone()]);
        }
        self.task_context = task;
        let resolved = name.map(|s| {
            self.library
                .as_ref()
                .and_then(|lib| lib.name_for_id(s))
                .unwrap_or(s)
                .to_owned()
        });
        let name = resolved.as_deref();
        self.reload_patterns(name)?;
        self.focus = if self
            .current_pattern()
            .is_some_and(|p| Some(p.name.as_str()) == name)
        {
            StudioFocus::Canvas
        } else {
            StudioFocus::Gallery
        };
        Ok(())
    }

    /// A running graph is immutable. Seed an independent editable working copy
    /// from its pinned graph even when the original library item has changed.
    pub fn edit_after_run(&mut self, run: &str, name: &str, flow: &Flow) -> Result<(), String> {
        let uid = run
            .parse::<poimen_sdk::control::Uuid>()
            .map_err(|_| "Invalid run identity")?;
        let resolved = self
            .library
            .as_ref()
            .and_then(|lib| lib.name_for_id(name))
            .unwrap_or(name)
            .to_owned();
        let name = resolved.as_str();
        self.filter.clear();
        self.update_filter();
        if let Some(pos) = self
            .patterns
            .iter()
            .position(|p| p.name == name && &p.flow == flow && p.tier != PatternTier::Builtin)
        {
            self.selected_pattern = pos;
        } else {
            let next = format!("{}-next", name.chars().take(48).collect::<String>());
            self.selected_pattern = self.patterns.len();
            self.patterns.push(ResolvedPattern {
                name: next,
                tier: PatternTier::Project,
                layers: vec![],
                path: None,
                flow: flow.clone(),
            });
            self.update_filter();
        }
        self.future_run = Some(uid.to_string());
        self.open_draft()?;
        self.focus = StudioFocus::Canvas;
        self.view = CanvasView::Spatial;
        self.notice = format!("Future revision from run {uid}");
        Ok(())
    }

    pub fn set_backlog_tasks(&mut self, tasks: Vec<BacklogTaskChoice>) {
        self.backlog_tasks = tasks;
    }

    pub fn reload_patterns(&mut self, select_name: Option<&str>) -> Result<(), String> {
        self.future_run = None;
        let mut all = match &mut self.library {
            Some(lib) => {
                let all = lib.catalog(&self.config_root, &self.cwd)?;
                lib.search(&self.filter)?;
                all
            }
            None => patterns::resolve_all_patterns(&self.config_root, &self.cwd)?,
        };
        // Show project first, then user, then event-driven built-ins, then v1 DAG built-ins.
        all.sort_by_key(|p| {
            let tier_rank = match p.tier {
                PatternTier::Project => 0u8,
                PatternTier::User => 1u8,
                PatternTier::Builtin => 2u8,
            };
            (tier_rank, !p.flow.is_event_driven(), p.name.clone())
        });
        self.patterns = all;
        self.update_filter();
        if let Some(target) = select_name {
            let filtered = self.filtered_indices();
            if let Some(pos) = filtered
                .iter()
                .position(|&idx| self.patterns[idx].name == target)
            {
                self.selected_pattern = pos;
            }
        }
        let max_idx = self.filtered_indices().len().saturating_sub(1);
        self.selected_pattern = self.selected_pattern.min(max_idx);
        self.dirty = false;
        self.connect_source = None;
        self.selected_node = 0;
        self.scroll_y = 0;
        self.open_draft()?;
        Ok(())
    }

    pub fn filtered_indices(&self) -> &[usize] {
        &self.visible
    }

    fn update_filter(&mut self) {
        let needle = self.filter.trim().to_ascii_lowercase();
        self.visible = self
            .patterns
            .iter()
            .enumerate()
            .filter(|(_, p)| {
                needle.is_empty()
                    || p.name.to_ascii_lowercase().contains(&needle)
                    || self.library.as_ref().is_some_and(|lib| lib.found(p))
                    || p.flow
                        .nodes
                        .iter()
                        .any(|n| n.role.to_ascii_lowercase().contains(&needle))
                    || p.tier.as_str().contains(&needle)
                    || p.flow
                        .summary
                        .as_deref()
                        .unwrap_or("")
                        .to_ascii_lowercase()
                        .contains(&needle)
            })
            .map(|(i, _)| i)
            .collect()
    }

    pub fn current_pattern(&self) -> Option<&ResolvedPattern> {
        let indices = self.filtered_indices();
        let real = *indices.get(self.selected_pattern)?;
        self.patterns.get(real)
    }

    fn current_pattern_mut(&mut self) -> Option<&mut ResolvedPattern> {
        let indices = self.filtered_indices();
        let real = *indices.get(self.selected_pattern)?;
        self.patterns.get_mut(real)
    }

    pub fn recompute_diagnostics(&mut self) {
        self.diagnostics = match self.current_pattern() {
            Some(p) if p.flow.requires_bindings() => {
                let mut issues = validate_flow_with_config(&p.flow, &self.config);
                match poimen_config::load_skill_catalog(
                    Some(&poimen_config::user_skills_dir(&self.config_root)),
                    Some(&poimen_config::project_skills_dir(&self.cwd)),
                    &self.config.skills,
                ) {
                    Ok(skills) => issues.extend(poimen_config::bindings::skill_diagnostics(
                        &p.flow,
                        &self.config,
                        &skills,
                    )),
                    Err(message) => issues.push(Diagnostic::error(
                        "nodes",
                        "skill_catalog_unavailable",
                        message,
                    )),
                }
                issues
            }
            Some(p) => validate_flow_with_config(&p.flow, &self.config),
            None => Vec::new(),
        };
    }

    fn open_draft(&mut self) -> Result<(), String> {
        self.proposal = Default::default();
        self.draft = None;
        self.checkpoint_due = None;
        self.recovery = None;
        self.source_editing = false;
        self.draft = match self.current_pattern().cloned() {
            Some(p) if p.path.is_some() && self.library.is_some() => {
                Some(self.library.as_mut().unwrap().read(&p)?)
            }
            Some(p) => Some(draft::Draft::open(&p)?),
            None => None,
        };
        self.layout = self
            .current_pattern()
            .map(|p| diagram::CanvasLayout::new(&p.flow))
            .unwrap_or_default();
        self.viewport = Default::default();
        self.port_offset = 0;
        self.recompute_diagnostics();
        self.recover_draft()
    }

    fn sync_from_draft(&mut self) {
        let Some(draft) = self.draft.as_ref() else {
            return;
        };
        self.dirty = draft.dirty();
        if self.recovery.is_some() {
            self.checkpoint_due =
                Some(std::time::Instant::now() + std::time::Duration::from_millis(400));
        }
        let flow = draft.graph().clone();
        self.selected_node = self
            .selected_node
            .min(diagram::len(&flow).saturating_sub(1));
        self.layout = diagram::CanvasLayout::new(&flow);
        self.viewport.invalidate();
        if let Some(p) = self.current_pattern_mut() {
            p.flow = flow;
        }
        self.recompute_diagnostics();
    }

    fn finish_graph_edit(&mut self) {
        let Some(flow) = self.current_pattern().map(|p| p.flow.clone()) else {
            return;
        };
        if let Some(draft) = self.draft.as_mut()
            && let Err(e) = draft.patch(&flow)
        {
            self.notice = e;
        }
        self.sync_from_draft();
    }

    fn ensure_valid_source(&self) -> Result<(), String> {
        let draft = self.draft.as_ref().ok_or("No source draft available")?;
        if let Some(e) = draft.error() {
            return Err(format!("Stale preview: {e}"));
        }
        Ok(())
    }

    fn ensure_editable(&self) -> Result<(), String> {
        self.ensure_valid_source()?;
        self.ensure_writable()
    }

    fn ensure_writable(&self) -> Result<(), String> {
        let p = self
            .current_pattern()
            .ok_or_else(|| "No pattern selected".to_owned())?;
        if p.tier == PatternTier::Builtin {
            return Err(
                "Built-in pattern is read-only. Press 'y' to duplicate into project or user scope."
                    .into(),
            );
        }
        Ok(())
    }

    /// Apply text returned from `$EDITOR` into the currently open form field (persona).
    pub fn apply_editor_result(&mut self, text: String) {
        if let (Some(idx), Some(form)) = (self.editor_field.take(), self.form.as_mut())
            && let Some(field) = form.fields.get_mut(idx)
        {
            field.value = text.trim_end().to_owned();
            self.notice = "Updated persona from $EDITOR".into();
        }
    }

    /// Apply a newly created role name returned from `#557`'s role creation modal.
    pub fn apply_created_role(&mut self, role_name: String, updated_config: &Config) {
        self.config = updated_config.clone();
        if let Some(form) = self.form.as_mut()
            && matches!(form.kind, FormKind::EditAgent { .. })
            && let Some(role_field) = form.fields.get_mut(1)
        {
            let mut opts: Vec<String> = self.config.roles.keys().cloned().collect();
            opts.push(NEW_ROLE_OPTION.into());
            role_field.kind = forms::FieldKind::Choice(opts);
            role_field.value = role_name;
        }
        self.recompute_diagnostics();
    }

    pub(crate) fn review_bindings(
        &mut self,
        data: &serde_json::Value,
        launch: StudioEffect,
    ) -> Result<(), String> {
        self.show_binding_plan(data, BindingLaunch::Event(launch))
    }

    fn show_binding_plan(
        &mut self,
        data: &serde_json::Value,
        launch: BindingLaunch,
    ) -> Result<(), String> {
        if let Some(reason) = data["diagnostic"].as_str() {
            return Err(reason.to_owned());
        }
        let nodes = data["nodes"].as_object().ok_or("Missing binding plan")?;
        let digest = data["review"]
            .as_str()
            .ok_or("Missing review digest")?
            .to_owned();
        let mut lines = vec![
            format!(
                "Workspace {} | {} | {} ({})",
                data["workspace"], data["cwd"], data["host"], data["schedule"]
            ),
            format!("Task: {}", data["task"]),
        ];
        for (id, node) in nodes {
            lines.push(format!(
                "{} | {} | {} / {} | account {} ({}) | {} access",
                id,
                node["role"],
                node["provider"],
                node["model"],
                node["account_id"],
                node["billing"],
                node["ceiling"]
            ));
            if let Some(version) = node["role_sha256"].as_str() {
                lines.push(format!("  Role version: {version:.12}"));
            }
            if let Some(tools) = node["tool_scope"].as_str() {
                lines.push(format!("  Tools: {tools}"));
            }
            if let Some(persona) = node["persona"].as_str() {
                lines.push(format!("  Persona: {persona}"));
            }
            lines.push(
                if node["worktree"] == true && data["no_worktree"] == false {
                    "  Work directory: agent worktree when available".into()
                } else {
                    "  Work directory: project".into()
                },
            );
            if let Some(skills) = node["skills"].as_object() {
                lines.push(format!(
                    "  Skills: {}",
                    skills
                        .iter()
                        .filter_map(|(name, version)| {
                            version.as_str().map(|value| format!("{name}@{value:.12}"))
                        })
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            if let Some(inputs) = node["inputs"].as_array() {
                lines.extend(
                    inputs
                        .iter()
                        .filter_map(|v| v.as_str())
                        .map(|s| format!("  {s}")),
                );
            }
        }
        self.binding_dialog = Some(BindingDialog {
            text: lines.join("\n"),
            digest,
            launch,
            scroll: 0,
        });
        Ok(())
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> StudioEffect {
        if key.kind == KeyEventKind::Release {
            return StudioEffect::Stay;
        }
        if let Some(dialog) = self.binding_dialog.as_mut() {
            match key.code {
                KeyCode::Down => dialog.scroll = dialog.scroll.saturating_add(1),
                KeyCode::Up => dialog.scroll = dialog.scroll.saturating_sub(1),
                KeyCode::Esc => self.binding_dialog = None,
                KeyCode::Enter => {
                    let dialog = self.binding_dialog.take().unwrap();
                    match &dialog.launch {
                        BindingLaunch::Event(effect) => {
                            self.reviewed_binding = Some(dialog.digest);
                            return effect.clone();
                        }
                        BindingLaunch::Saved(tier, command) => {
                            let mut command = command.clone();
                            if let poimen_sdk::library::Command::Start {
                                binding_fingerprint,
                                ..
                            } = &mut command
                            {
                                *binding_fingerprint = Some(dialog.digest.clone());
                            }
                            match self.launch_saved(command, *tier) {
                                Ok(message) => self.notice = message,
                                Err(e) => {
                                    self.notice = e;
                                    self.binding_dialog = Some(dialog);
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
            return StudioEffect::Stay;
        }
        self.notice.clear();

        if self.form.is_none()
            && key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('z' | 'y'))
        {
            if let Some(draft) = self.draft.as_mut() {
                draft.history(key.code == KeyCode::Char('y'));
            }
            self.connect_source = None;
            self.sync_from_draft();
            return StudioEffect::Stay;
        }
        if self.source_editing {
            self.source_key(key);
            return StudioEffect::Stay;
        }
        if self.form.is_some() {
            return self.handle_form_key(key);
        }

        if self.view == CanvasView::Spatial && self.focus == StudioFocus::Canvas {
            let delta = match key.code {
                KeyCode::Left => Some((-1, 0)),
                KeyCode::Right => Some((1, 0)),
                KeyCode::Up => Some((0, -1)),
                KeyCode::Down => Some((0, 1)),
                _ => None,
            };
            if let Some((x, y)) = delta {
                if key.modifiers.contains(KeyModifiers::SHIFT) {
                    if let Err(e) = self.ensure_editable() {
                        self.notice = e;
                    } else {
                        let idx = self.selected_node;
                        if let Some(p) = self.current_pattern_mut() {
                            let mut pos = diagram::position(&p.flow, idx);
                            pos.x = pos.x.saturating_add(x);
                            pos.y = pos.y.saturating_add(y);
                            if let Some(n) = p.flow.nodes.get_mut(idx) {
                                n.position = Some(pos);
                                self.finish_graph_edit();
                            } else {
                                self.notice = "Topic position follows the layout".into();
                            }
                        }
                    }
                } else {
                    self.viewport.pan(x * 4, y * 2);
                }
                return StudioEffect::Stay;
            }
            match key.code {
                KeyCode::Char('+') => self.viewport.zoom(1.25),
                KeyCode::Char('-') => self.viewport.zoom(0.8),
                KeyCode::Char('f') => self.viewport.fit(&self.layout),
                KeyCode::Char(']') => {
                    self.port_offset = (self.port_offset + 1).min(
                        self.layout
                            .ports(self.selected_node)
                            .count()
                            .saturating_sub(1),
                    )
                }
                KeyCode::Char('[') => self.port_offset = self.port_offset.saturating_sub(1),
                _ => {}
            }
        }
        if matches!(key.code, KeyCode::Char('r' | 'w' | 'y'))
            && let Err(e) = self.ensure_valid_source()
        {
            self.notice = e;
            return StudioEffect::Stay;
        }
        if self.dirty && matches!(key.code, KeyCode::Char('/' | 'N')) {
            self.notice = "Save the draft or undo its edits before switching patterns".into();
            return StudioEffect::Stay;
        }
        match key.code {
            KeyCode::Char('i') if self.view == CanvasView::Toml => self.begin_source(),
            KeyCode::Char('e') if self.view == CanvasView::Toml => self.begin_source(),
            KeyCode::Char('R') => self.library_restore(),
            KeyCode::Char('n') => self.library_rename(),
            KeyCode::Char('P') => self.prompt(),
            KeyCode::Char('S') if self.view == CanvasView::Proposal => {
                match self.request_proposal() {
                    Ok(e) => return e,
                    Err(e) => self.notice = e,
                }
            }
            KeyCode::Char('A') if self.view == CanvasView::Proposal => {
                if let Err(e) = self.apply_proposal() {
                    self.notice = e;
                }
            }
            KeyCode::Char('b') => {
                self.view = CanvasView::Spatial;
                self.focus = StudioFocus::Canvas;
            }
            KeyCode::Char('M') => self.jump_to_source(),
            KeyCode::Esc if self.connect_source.is_some() => {
                self.connect_source = None;
                self.notice = "Cancelled connection".into();
            }
            KeyCode::Esc if self.focus == StudioFocus::Canvas => {
                self.focus = StudioFocus::Gallery;
            }
            KeyCode::Esc | KeyCode::Char('q') => {
                if let Err(e) = self.checkpoint() {
                    self.notice = e;
                    return StudioEffect::Stay;
                }
                return StudioEffect::Close;
            }
            KeyCode::Char('/') => {
                self.form = Some(StudioForm::fields(
                    FormKind::Filter,
                    "Filter patterns",
                    vec![FormField::text(
                        "Query",
                        self.filter.clone(),
                        "Filter by name, scope or summary (blank clears)",
                    )],
                ));
            }
            KeyCode::Char('v') => {
                self.view = self.view.next();
                self.scroll_y = 0;
            }
            KeyCode::Char('t') => {
                self.view = if self.view == CanvasView::Tree {
                    CanvasView::Diagram
                } else {
                    CanvasView::Tree
                };
                self.scroll_y = 0;
            }
            KeyCode::Char('g') => {
                self.view = if self.view == CanvasView::Guide {
                    CanvasView::Diagram
                } else {
                    CanvasView::Guide
                };
                self.scroll_y = 0;
            }
            KeyCode::Char('m') => {
                self.view = if self.view == CanvasView::Toml {
                    CanvasView::Diagram
                } else {
                    CanvasView::Toml
                };
                self.scroll_y = 0;
            }
            KeyCode::PageDown | KeyCode::Char('J') => {
                self.scroll_y = self.scroll_y.saturating_add(5);
            }
            KeyCode::PageUp | KeyCode::Char('K') => {
                self.scroll_y = self.scroll_y.saturating_sub(5);
            }
            KeyCode::Down | KeyCode::Char('j') => self.move_vertical(1),
            KeyCode::Up | KeyCode::Char('k') => self.move_vertical(-1),
            KeyCode::Right | KeyCode::Char('l') | KeyCode::Tab => self.move_right(),
            KeyCode::Left | KeyCode::Char('h') => self.move_left(),
            KeyCode::Char('N') => self.open_new_pattern_form(),
            KeyCode::Char('y') => self.open_duplicate_form(),
            KeyCode::Char('w') => self.open_save_form(),
            KeyCode::Char('D') => self.open_delete_form(),
            KeyCode::Char('r') if self.future_run.is_some() => {
                self.notice = "Save this future revision before starting another run".into()
            }
            KeyCode::Char('r') => self.open_run_form(),
            // Canvas editing actions
            KeyCode::Char('a') => self.open_agent_form(None),
            KeyCode::Char('T') => self.open_topic_form(None),
            KeyCode::Char('e') | KeyCode::Enter => {
                if self.focus == StudioFocus::Gallery {
                    if let (Some(task), Some(name)) = (
                        &self.task_context,
                        self.current_pattern().map(|p| p.name.clone()),
                    ) && let Some(lib) = &mut self.library
                    {
                        if let Err(e) = lib.select_for_task(&task.uid, &name) {
                            self.notice = e;
                            return StudioEffect::Stay;
                        }
                        self.notice = format!("Selected {name} for task #{}", task.id);
                    }
                    self.focus = StudioFocus::Canvas;
                } else if self.connect_source.is_some() {
                    self.finish_connect();
                } else {
                    self.open_edit_selected_form();
                }
            }
            KeyCode::Char('c') => {
                if self.connect_source.is_some() {
                    self.finish_connect();
                } else if let Err(e) = self.ensure_editable() {
                    self.notice = e;
                } else if let Some(lbl) = self
                    .current_pattern()
                    .filter(|p| diagram::len(&p.flow) > 0)
                    .map(|p| diagram::label(&p.flow, self.selected_node))
                {
                    self.focus = StudioFocus::Canvas;
                    self.connect_source = Some(self.selected_node);
                    self.notice = format!(
                        "Connecting from {lbl} — select target and press 'c' or Enter (Esc cancels)"
                    );
                }
            }
            KeyCode::Char('x') | KeyCode::Char('d') => self.delete_selected_element(),
            KeyCode::Char('s') | KeyCode::Char(' ') => self.toggle_starter(),
            KeyCode::Char('o') => self.set_coordinator(),
            _ => {}
        }
        StudioEffect::Stay
    }

    fn move_vertical(&mut self, delta: isize) {
        if self.focus == StudioFocus::Gallery {
            let len = self.filtered_indices().len();
            if len == 0 {
                return;
            }
            let next =
                (self.selected_pattern as isize + delta).clamp(0, (len - 1) as isize) as usize;
            if next != self.selected_pattern {
                if self.dirty {
                    self.notice =
                        "Save the draft or undo its edits before switching patterns".into();
                    return;
                }
                self.future_run = None;
                self.selected_pattern = next;
                self.selected_node = 0;
                self.connect_source = None;
                self.scroll_y = 0;
                self.dirty = false;
                if let Err(e) = self.open_draft() {
                    self.notice = e;
                }
            }
        } else if matches!(self.view, CanvasView::Toml | CanvasView::Guide) {
            self.scroll_y = self.scroll_y.saturating_add_signed(delta);
        } else if let Some(p) = self.current_pattern() {
            let total = diagram::len(&p.flow);
            if total > 0 {
                self.port_offset = 0;
                self.selected_node =
                    (self.selected_node as isize + delta).clamp(0, (total - 1) as isize) as usize;
            }
        }
    }

    fn move_right(&mut self) {
        if self.focus == StudioFocus::Gallery {
            self.focus = StudioFocus::Canvas;
        } else if let Some(p) = self.current_pattern() {
            self.selected_node = diagram::step_right(&p.flow, self.selected_node);
        }
    }

    fn move_left(&mut self) {
        if self.focus == StudioFocus::Canvas {
            if let Some(p) = self.current_pattern()
                && let Some(prev) = diagram::step_left(&p.flow, self.selected_node)
            {
                self.selected_node = prev;
                return;
            }
            self.focus = StudioFocus::Gallery;
        }
    }

    fn finish_connect(&mut self) {
        if let Err(e) = self.ensure_editable() {
            self.notice = e;
            self.connect_source = None;
            return;
        }
        let Some(from) = self.connect_source.take() else {
            return;
        };
        let to = self.selected_node;
        if let Some(p) = self.current_pattern()
            && !p.flow.is_event_driven()
            && from != to
            && let (Some(src), Some(dst)) = (p.flow.nodes.get(from), p.flow.nodes.get(to))
        {
            let typed = p.flow.version == poimen_domain::flow::VERSION_V3;
            let mut ports = dst
                .inputs
                .iter()
                .filter(|i| typed || i.format == src.output)
                .map(|i| i.name.clone())
                .collect::<Vec<_>>();
            let create = "(new input)";
            ports.push(create.into());
            let mut fields = vec![
                FormField::choice(
                    "Target port",
                    ports[0].clone(),
                    ports,
                    "Select an input; submitting an existing edge disconnects it",
                ),
                FormField::text("New input", &src.id, "Used when creating an input"),
            ];
            if typed {
                let outputs = std::iter::once("result".to_owned())
                    .chain(src.outputs.iter().map(|o| o.name.clone()))
                    .collect();
                fields.push(FormField::choice(
                    "Source port",
                    "result",
                    outputs,
                    "Named output on the source node",
                ));
            }
            self.form = Some(StudioForm::fields(
                FormKind::Wire { from, to },
                format!(
                    "{}.{} ({}) -> {}",
                    src.id,
                    if typed { "result" } else { "out" },
                    src.output,
                    dst.id
                ),
                fields,
            ));
            return;
        }
        let res = self
            .current_pattern_mut()
            .map(|p| diagram::toggle_connection(&mut p.flow, from, to));
        match res {
            Some(Ok(msg)) => {
                self.dirty = true;
                self.notice = msg;
                self.finish_graph_edit();
            }
            Some(Err(e)) => self.notice = e,
            None => {}
        }
    }

    fn delete_selected_element(&mut self) {
        if let Err(e) = self.ensure_editable() {
            self.notice = e;
            return;
        }
        let idx = self.selected_node;
        let removed = self.current_pattern_mut().and_then(|p| {
            let name = diagram::remove(&mut p.flow, idx)?;
            let new_len = diagram::len(&p.flow);
            Some((name, new_len))
        });
        if let Some((name, new_len)) = removed {
            self.selected_node = self.selected_node.min(new_len.saturating_sub(1));
            self.connect_source = None;
            self.dirty = true;
            self.notice = format!("Removed {name} and its links");
            self.finish_graph_edit();
        }
    }

    fn toggle_starter(&mut self) {
        if let Err(e) = self.ensure_editable() {
            self.notice = e;
            return;
        }
        let idx = self.selected_node;
        let msg = self.current_pattern_mut().and_then(|p| {
            let node = p.flow.nodes.get_mut(idx)?;
            node.start = !node.start;
            Some(format!(
                "{} starter = {}",
                node.id,
                if node.start { "true" } else { "false" }
            ))
        });
        match msg {
            Some(m) => {
                self.dirty = true;
                self.notice = m;
                self.finish_graph_edit();
            }
            None => self.notice = "Select an agent to toggle starter".into(),
        }
    }

    fn set_coordinator(&mut self) {
        if let Err(e) = self.ensure_editable() {
            self.notice = e;
            return;
        }
        let idx = self.selected_node;
        let msg = self.current_pattern_mut().and_then(|p| {
            let id = p.flow.nodes.get(idx)?.id.clone();
            p.flow.coordinator = id.clone();
            Some(format!("Coordinator set to {id}"))
        });
        match msg {
            Some(m) => {
                self.dirty = true;
                self.notice = m;
                self.finish_graph_edit();
            }
            None => self.notice = "Select an agent to make coordinator".into(),
        }
    }

    fn role_options(&self) -> Vec<String> {
        let mut opts: Vec<String> = self.config.roles.keys().cloned().collect();
        opts.push(NEW_ROLE_OPTION.into());
        opts
    }

    fn vendor_options(&self) -> Vec<String> {
        let mut opts = vec![String::new()];
        opts.extend(self.config.vendors.keys().cloned());
        opts
    }

    fn open_agent_form(&mut self, index: Option<usize>) {
        if let Err(e) = self.ensure_editable() {
            self.notice = e;
            return;
        }
        let role_opts = self.role_options();
        let vendor_opts = self.vendor_options();
        let ceilings = vec![
            String::new(),
            PermissionCeiling::Deny.as_str().into(),
            PermissionCeiling::Ask.as_str().into(),
            PermissionCeiling::Edit.as_str().into(),
            PermissionCeiling::Full.as_str().into(),
        ];

        let existing = index.and_then(|i| self.current_pattern()?.flow.nodes.get(i).cloned());
        let requirements = existing.as_ref().and_then(|node| node.requires.clone());
        let required = requirements.clone().unwrap_or_default();
        let (title, id, role, vendor, model, replicas, group, ceiling, start, persona) =
            match existing {
                Some(n) => {
                    let replicas = n.effective_replicas().to_string();
                    (
                        format!("Edit agent '{}'", n.id),
                        n.id,
                        n.role,
                        n.vendor.unwrap_or_default(),
                        n.model.unwrap_or_default(),
                        replicas,
                        n.consumer_group.unwrap_or_default(),
                        n.max_permission_ceiling.unwrap_or_default(),
                        n.start,
                        n.persona.unwrap_or_default(),
                    )
                }
                None => {
                    let count = self
                        .current_pattern()
                        .map(|p| p.flow.nodes.len() + 1)
                        .unwrap_or(1);
                    let default_role = self
                        .config
                        .roles
                        .keys()
                        .find(|r| r.as_str() == "coder")
                        .or_else(|| self.config.roles.keys().next())
                        .cloned()
                        .unwrap_or_else(|| "coder".into());
                    (
                        "Add agent".into(),
                        format!("agent-{count}"),
                        default_role,
                        String::new(),
                        String::new(),
                        "1".into(),
                        String::new(),
                        String::new(),
                        false,
                        String::new(),
                    )
                }
            };

        self.form = Some(StudioForm::fields(
            FormKind::EditAgent { index },
            title,
            vec![
                FormField::text("Agent ID", id, "Lowercase slug (a-z, 0-9, -, _)"),
                FormField::choice(
                    "Role",
                    role,
                    role_opts,
                    "←/→ cycle roles (includes + nuevo rol…)",
                ),
                FormField::choice("Vendor", vendor, vendor_opts, "Blank = role default"),
                FormField::text("Model", model, "Blank = vendor default"),
                FormField::text("Replicas", replicas, "1..=32"),
                FormField::text("Consumer group", group, "Blank = agent ID"),
                FormField::choice("Max ceiling", ceiling, ceilings, "Blank = role ceiling"),
                FormField::boolean("Starter", start, "Space/←/→ toggle initial goal delivery"),
                FormField::long_text("Persona", persona, "Ctrl-e to edit multi-line in $EDITOR"),
                FormField::boolean(
                    "Bind locally",
                    requirements.is_some(),
                    "Require an approved account and an exact catalog model",
                ),
                FormField::text(
                    "Capabilities",
                    required.capabilities.join(", "),
                    "Comma-separated adapter capabilities",
                ),
                FormField::text(
                    "Required skills",
                    required.skills.join(", "),
                    "Comma-separated skill names",
                ),
                FormField::choice(
                    "Billing",
                    required.billing.unwrap_or_default(),
                    ["", "subscription", "api_key", "cloud"]
                        .iter()
                        .map(|s| s.to_string())
                        .collect(),
                    "Blank = review the selected account billing",
                ),
            ],
        ));
    }

    fn open_topic_form(&mut self, index: Option<usize>) {
        if let Err(e) = self.ensure_editable() {
            self.notice = e;
            return;
        }
        let existing = index.and_then(|i| {
            let p = self.current_pattern()?;
            p.flow.topics.get(i - p.flow.nodes.len()).cloned()
        });
        let (title, name, partitions, max_messages) = match existing {
            Some(t) => (
                format!("Edit topic '#{}'", t.name),
                t.name,
                t.partitions.to_string(),
                t.max_messages.map(|m| m.to_string()).unwrap_or_default(),
            ),
            None => {
                let count = self
                    .current_pattern()
                    .map(|p| p.flow.topics.len() + 1)
                    .unwrap_or(1);
                (
                    "Add topic".into(),
                    format!("topic-{count}"),
                    "1".into(),
                    "20".into(),
                )
            }
        };
        self.form = Some(StudioForm::fields(
            FormKind::EditTopic { index },
            title,
            vec![
                FormField::text("Topic name", name, "Lowercase slug"),
                FormField::text("Partitions", partitions, "1..=32"),
                FormField::text(
                    "Max messages",
                    max_messages,
                    "Blank = unlimited (required on loops)",
                ),
            ],
        ));
    }

    fn open_edit_selected_form(&mut self) {
        let Some(p) = self.current_pattern() else {
            return;
        };
        let idx = self.selected_node;
        if idx < p.flow.nodes.len() {
            self.open_agent_form(Some(idx));
        } else if idx < diagram::len(&p.flow) {
            self.open_topic_form(Some(idx));
        }
    }

    fn open_new_pattern_form(&mut self) {
        let mut sources = vec!["scratch".to_owned()];
        sources.extend(self.patterns.iter().map(|p| p.name.clone()));
        self.form = Some(StudioForm::fields(
            FormKind::NewPattern,
            "New pattern (from scratch or template)",
            vec![
                FormField::choice(
                    "Base",
                    "scratch",
                    sources,
                    "←/→ choose 'scratch' or any template",
                ),
                FormField::choice(
                    "Scope",
                    "project",
                    vec!["project".into(), "user".into()],
                    "←/→ choose project or user",
                ),
                FormField::text("Pattern name", "", "Lowercase slug"),
            ],
        ));
    }

    fn open_duplicate_form(&mut self) {
        let Some(p) = self.current_pattern() else {
            return;
        };
        let default_name = format!("{}-copy", p.name);
        self.form = Some(StudioForm::fields(
            FormKind::DuplicatePattern,
            format!("Duplicate '{}'", p.name),
            vec![
                FormField::choice(
                    "Scope",
                    "project",
                    vec!["project".into(), "user".into()],
                    "←/→ choose project or user",
                ),
                FormField::text("New name", default_name, "Lowercase slug"),
            ],
        ));
    }

    fn open_save_form(&mut self) {
        let Some(p) = self.current_pattern() else {
            return;
        };
        if p.tier == PatternTier::Builtin {
            self.notice = "Built-in patterns are read-only; opening Save-As / Duplicate...".into();
            self.open_duplicate_form();
            return;
        }
        let scope = match p.tier {
            PatternTier::User if self.task_context.is_none() => "user",
            _ => "project",
        };
        self.form = Some(StudioForm::fields(
            FormKind::SavePattern,
            format!("Save '{}'", p.name),
            vec![
                FormField::choice(
                    "Scope",
                    scope,
                    vec!["project".into(), "user".into()],
                    "←/→ project or user (exact path shown below)",
                ),
                FormField::text("Pattern name", p.name.clone(), "Lowercase slug"),
            ],
        ));
    }

    fn open_delete_form(&mut self) {
        let Some(p) = self.current_pattern() else {
            return;
        };
        if p.tier == PatternTier::Builtin {
            self.notice = "Built-in patterns are read-only and cannot be deleted".into();
            return;
        }
        let path_str = p
            .path
            .as_ref()
            .map(|x| x.display().to_string())
            .unwrap_or_else(|| p.name.clone());
        self.form = Some(StudioForm::confirm(
            FormKind::DeletePattern,
            "Delete pattern",
            format!(
                "Delete {} pattern '{}' ({path_str})? [y/N]",
                p.tier.as_str(),
                p.name
            ),
        ));
    }

    pub(crate) fn select_run(&mut self, name: &str, goal: Option<&str>) -> Result<(), String> {
        self.selected_pattern = self
            .patterns
            .iter()
            .position(|p| p.name == name)
            .ok_or_else(|| format!("Reopen pattern {name} in Patterns Studio"))?;
        self.open_run_form();
        if let (Some(form), Some(goal)) = (&mut self.form, goal) {
            form.fields[1].value = goal.to_owned();
        }
        Ok(())
    }

    fn open_run_form(&mut self) {
        if self.dirty {
            self.notice = "Save the draft before starting a run".into();
            return;
        }
        let Some(p) = self.current_pattern() else {
            return;
        };
        let mut task_opts = vec!["(custom goal)".to_owned()];
        for t in &self.backlog_tasks {
            task_opts.push(format!("#{} {} [{}]", t.id, t.title, t.state));
        }
        let selected = self
            .task_context
            .as_ref()
            .map(|t| format!("#{} {} [{}]", t.id, t.title, t.state))
            .unwrap_or_else(|| "(custom goal)".to_owned());
        let title = format!("Run pattern '{}' ({} agents)", p.name, p.flow.nodes.len());
        self.run_request = Some(poimen_sdk::control::Uuid::now_v7());
        self.form = Some(StudioForm::fields(
            FormKind::RunPattern,
            title,
            vec![
                FormField::choice(
                    "Backlog task",
                    selected,
                    task_opts,
                    "←/→ pick a backlog task or leave custom goal",
                ),
                FormField::text(
                    "Goal",
                    "",
                    "Goal text (optional if a backlog task is selected)",
                ),
            ],
        ));
    }

    fn handle_form_key(&mut self, key: KeyEvent) -> StudioEffect {
        let action = match self.form.as_mut() {
            Some(f) => f.handle_key(key),
            None => return StudioEffect::Stay,
        };
        match action {
            FormAction::Stay => StudioEffect::Stay,
            FormAction::Cancel => {
                self.form = None;
                self.editor_field = None;
                StudioEffect::Stay
            }
            FormAction::OpenEditor {
                field_index,
                initial,
            } => {
                self.editor_field = Some(field_index);
                StudioEffect::OpenEditor {
                    initial,
                    suffix: "persona.md",
                }
            }
            FormAction::TriggerNewRole => StudioEffect::RequestNewRole,
            FormAction::Submit => self.submit_form(),
        }
    }

    fn submit_form(&mut self) -> StudioEffect {
        let Some(form) = self.form.clone() else {
            return StudioEffect::Stay;
        };
        let result: Result<StudioEffect, String> = match form.kind {
            FormKind::Filter => {
                let query = form.val(0).trim();
                if let Some(lib) = &mut self.library
                    && let Err(err) = lib.search(query)
                {
                    self.form.as_mut().unwrap().error = Some(err);
                    return StudioEffect::Stay;
                }
                self.filter = query.into();
                self.update_filter();
                self.selected_pattern = 0;
                self.selected_node = 0;
                self.scroll_y = 0;
                self.open_draft().map(|()| StudioEffect::Stay)
            }
            FormKind::Rename | FormKind::Restore => self.change_library(&form),
            FormKind::Prompt => self.prepare_prompt(&form),
            FormKind::Wire { from, to } => {
                let port = if form.val(0) == "(new input)" {
                    form.val(1)
                } else {
                    form.val(0)
                };
                self.current_pattern_mut()
                    .ok_or_else(|| "No pattern selected".to_owned())
                    .and_then(|p| {
                        diagram::wire_output(
                            &mut p.flow,
                            from,
                            to,
                            form.fields.get(2).map_or("result", |f| &f.value),
                            port,
                        )
                    })
                    .map(|message| {
                        self.notice = message;
                        self.finish_graph_edit();
                        StudioEffect::Stay
                    })
            }
            FormKind::EditAgent { index } => self
                .apply_agent_form(&form, index)
                .map(|()| StudioEffect::Stay),
            FormKind::EditTopic { index } => self
                .apply_topic_form(&form, index)
                .map(|()| StudioEffect::Stay),
            FormKind::NewPattern => self.apply_new_pattern_form(&form),
            FormKind::DuplicatePattern => self.apply_duplicate_form(&form),
            FormKind::SavePattern => self.apply_save_form(&form),
            FormKind::DeletePattern => self.apply_delete_form(),
            FormKind::RunPattern => self.apply_run_form(&form),
        };
        match result {
            Ok(effect) => {
                self.form = None;
                self.editor_field = None;
                effect
            }
            Err(err) => {
                if let Some(f) = self.form.as_mut() {
                    f.error = Some(err);
                }
                StudioEffect::Stay
            }
        }
    }

    fn apply_agent_form(&mut self, form: &StudioForm, index: Option<usize>) -> Result<(), String> {
        let id = form.val(0).trim().to_owned();
        poimen_config::validate_slug(&id)?;
        let role = form.val(1).trim().to_owned();
        if role == NEW_ROLE_OPTION || role.is_empty() {
            return Err("Select a valid role".into());
        }
        let vendor = (!form.val(2).trim().is_empty()).then(|| form.val(2).trim().to_owned());
        let model = (!form.val(3).trim().is_empty()).then(|| form.val(3).trim().to_owned());
        let replicas: u32 = form
            .val(4)
            .trim()
            .parse()
            .map_err(|_| "Replicas must be an integer 1..=32".to_owned())?;
        if !(1..=32).contains(&replicas) {
            return Err("Replicas must be 1..=32".into());
        }
        let group = (!form.val(5).trim().is_empty()).then(|| form.val(5).trim().to_owned());
        let ceiling = (!form.val(6).trim().is_empty()).then(|| form.val(6).trim().to_owned());
        let start = form.val(7) == "true";
        let persona = (!form.val(8).trim().is_empty()).then(|| form.val(8).to_owned());

        let list = |index| {
            form.val(index)
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        };
        let requires = if form.val(9) == "true" {
            Some(poimen_domain::flow::BindingRequirements {
                billing: (!form.val(12).is_empty()).then(|| form.val(12).to_owned()),
                capabilities: list(10),
                skills: list(11),
            })
        } else {
            None
        };
        let Some(p) = self.current_pattern_mut() else {
            return Err("No pattern selected".into());
        };
        match index {
            Some(i) => {
                if p.flow.nodes[i].id != id {
                    diagram::rename(&mut p.flow, i, &id)?;
                }
                let node = &mut p.flow.nodes[i];
                node.requires = requires;
                node.role = role;
                node.vendor = vendor;
                node.model = model;
                node.replicas = (replicas > 1).then_some(replicas);
                node.consumer_group = group;
                node.max_permission_ceiling = ceiling;
                node.start = start;
                node.persona = persona;
            }
            None => {
                if p.flow.nodes.iter().any(|n| n.id == id) {
                    return Err(format!("Agent ID {id:?} already exists"));
                }
                p.flow.nodes.push(Node {
                    outputs: Vec::new(),
                    join: None,
                    id: id.clone(),
                    requires,
                    role,
                    output: "text".into(),
                    inputs: Vec::new(),
                    max_attempts: None,
                    timeout_secs: None,
                    max_permission_ceiling: ceiling,
                    persona,
                    replicas: (replicas > 1).then_some(replicas),
                    consumer_group: group,
                    start,
                    vendor,
                    model,
                    publishes: Vec::new(),
                    consumes: Vec::new(),
                    position: None,
                });
                if p.flow.coordinator.is_empty() {
                    p.flow.coordinator = id.clone();
                }
                self.selected_node = p.flow.nodes.len() - 1;
            }
        }
        self.dirty = true;
        self.notice = format!("Updated agent '{id}'");
        self.finish_graph_edit();
        Ok(())
    }

    fn apply_topic_form(&mut self, form: &StudioForm, index: Option<usize>) -> Result<(), String> {
        let name = form.val(0).trim().to_owned();
        poimen_config::validate_slug(&name)?;
        let partitions: u32 = form
            .val(1)
            .trim()
            .parse()
            .map_err(|_| "Partitions must be an integer 1..=32".to_owned())?;
        if !(1..=32).contains(&partitions) {
            return Err("Partitions must be 1..=32".into());
        }
        let max_messages = if form.val(2).trim().is_empty() {
            None
        } else {
            let m: u32 = form
                .val(2)
                .trim()
                .parse()
                .map_err(|_| "Max messages must be a positive integer".to_owned())?;
            if m == 0 {
                return Err("Max messages must be >= 1".into());
            }
            Some(m)
        };

        let Some(p) = self.current_pattern_mut() else {
            return Err("No pattern selected".into());
        };
        match index {
            Some(idx) => {
                let ti = idx - p.flow.nodes.len();
                if p.flow.topics[ti].name != name {
                    diagram::rename(&mut p.flow, idx, &name)?;
                }
                p.flow.topics[ti].partitions = partitions;
                p.flow.topics[ti].max_messages = max_messages;
            }
            None => {
                if p.flow.topics.iter().any(|t| t.name == name) {
                    return Err(format!("Topic #{name} already exists"));
                }
                p.flow.topics.push(TopicSpec {
                    name: name.clone(),
                    partitions,
                    max_messages,
                    description: None,
                });
                self.selected_node = p.flow.nodes.len() + p.flow.topics.len() - 1;
            }
        }
        self.dirty = true;
        self.notice = format!("Updated topic '#{name}'");
        self.finish_graph_edit();
        Ok(())
    }

    fn apply_new_pattern_form(&mut self, form: &StudioForm) -> Result<StudioEffect, String> {
        let base = form.val(0).trim();
        let scope = if form.val(1) == "user" {
            PatternScope::User
        } else {
            PatternScope::Project
        };
        let name = form.val(2).trim().to_owned();
        poimen_config::validate_slug(&name)?;

        let flow = if base == "scratch" {
            let mut starter = patterns::starter_flow_for_kind(
                FlowKind::OrchestratorWorker,
                Some(format!("Custom pattern {name}")),
            );
            starter.summary = Some(format!("Custom pattern {name}"));
            starter.when_to_use = Some("Describe when to use this team".into());
            starter
        } else {
            self.patterns
                .iter()
                .find(|p| p.name == base)
                .map(|p| p.flow.clone())
                .ok_or_else(|| format!("Unknown template {base:?}"))?
        };

        let saved_path = self.write_source(scope, &name, &patterns::preview_toml(&flow)?, false)?;
        self.reload_patterns(Some(&name))?;
        self.focus = StudioFocus::Canvas;
        self.notice = format!("Created '{}' at {}", name, saved_path.display());
        Ok(StudioEffect::PatternsChanged)
    }

    fn apply_duplicate_form(&mut self, form: &StudioForm) -> Result<StudioEffect, String> {
        let scope = if form.val(0) == "user" {
            PatternScope::User
        } else {
            PatternScope::Project
        };
        let name = form.val(1).trim().to_owned();
        poimen_config::validate_slug(&name)?;
        self.ensure_valid_source()?;
        let source = self.draft.as_ref().unwrap().source().to_owned();
        let saved_path = scope
            .dir(&self.config_root, &self.cwd)
            .join(format!("{name}.toml"));
        let original = self.current_pattern().and_then(|p| {
            (p.tier.as_str() == scope.as_str()
                && !self.dirty
                && p.path.as_ref()?.extension()?.to_str() == Some("toml"))
            .then(|| (p.tier, p.name.clone()))
        });
        if let (Some((tier, old)), Some(lib)) = (original, self.library.as_mut()) {
            let head = lib.head(tier, &old)?;
            lib.command(
                tier,
                poimen_sdk::library::Command::Duplicate {
                    id: head.id,
                    revision: head.revision,
                    name: name.clone(),
                },
            )?;
        } else {
            self.write_source(scope, &name, &source, false)?;
        }
        self.filter.clear();
        self.reload_scope(scope, &name)?;
        self.focus = StudioFocus::Canvas;
        self.notice = format!("Duplicated to {}", saved_path.display());
        Ok(StudioEffect::PatternsChanged)
    }

    fn reload_scope(&mut self, scope: PatternScope, name: &str) -> Result<(), String> {
        self.reload_patterns(Some(name))?;
        if self
            .current_pattern()
            .is_none_or(|p| p.name != name || p.tier.as_str() != scope.as_str())
            && let Some(pos) = self.visible.iter().position(|i| {
                let p = &self.patterns[*i];
                p.name == name && p.tier.as_str() == scope.as_str()
            })
        {
            self.selected_pattern = pos;
            self.open_draft()?;
        }
        Ok(())
    }

    fn write_source(
        &mut self,
        scope: PatternScope,
        name: &str,
        source: &str,
        overwrite: bool,
    ) -> Result<PathBuf, String> {
        if let Some(lib) = self.library.as_mut() {
            let tier = match scope {
                PatternScope::Project => PatternTier::Project,
                PatternScope::User => PatternTier::User,
            };
            let base = if overwrite {
                Some(lib.head(tier, name)?)
            } else {
                None
            };
            lib.save(tier, name, source, base)?;
            return Ok(scope
                .dir(&self.config_root, &self.cwd)
                .join(format!("{name}.toml")));
        }
        patterns::save_pattern_text(&self.config_root, &self.cwd, scope, name, source, overwrite)
    }

    fn apply_save_form(&mut self, form: &StudioForm) -> Result<StudioEffect, String> {
        let scope = if form.val(0) == "user" {
            PatternScope::User
        } else {
            PatternScope::Project
        };
        let name = form.val(1).trim().to_owned();
        poimen_config::validate_slug(&name)?;
        let flow = self
            .current_pattern()
            .ok_or_else(|| "No pattern selected".to_owned())?
            .flow
            .clone();
        if let Some(err) = validate_flow_with_config(&flow, &self.config)
            .into_iter()
            .find(|d| d.is_error())
        {
            return Err(format!("{}: {}", err.path, err.message));
        }
        self.ensure_valid_source()?;
        let draft = self.draft.as_ref().unwrap();
        let p = self.current_pattern().unwrap();
        let same_layer = p.name == name && scope.as_str() == p.tier.as_str();
        if same_layer && self.recovery.as_ref().is_some_and(|r| r.conflict) {
            return Err("Revision conflict. Save the recovered draft under a new name.".into());
        }
        if same_layer && let Some(path) = &p.path {
            let head = patterns::read_pattern_source(path)?;
            if Some(&head) != draft.file_base.as_ref() {
                let first = head
                    .lines()
                    .zip(draft.file_base.as_deref().unwrap_or("").lines())
                    .position(|(a, b)| a != b)
                    .unwrap_or_else(|| {
                        head.lines()
                            .count()
                            .min(draft.file_base.as_deref().unwrap_or("").lines().count())
                    });
                return Err(format!(
                    "Revision conflict at line {} in {}. Draft retained.",
                    first + 1,
                    path.display()
                ));
            }
        }
        let overwrite = same_layer && p.path.is_some();
        let source = draft.source().to_owned();
        let saved_path = self.write_source(scope, &name, &source, overwrite)?;
        self.clear_checkpoint()?;
        self.filter.clear();
        self.reload_scope(scope, &name)?;
        self.notice = format!("Saved to {}", saved_path.display());
        Ok(StudioEffect::PatternsChanged)
    }

    fn apply_delete_form(&mut self) -> Result<StudioEffect, String> {
        let p = self
            .current_pattern()
            .ok_or_else(|| "No pattern selected".to_owned())?;
        let scope = match p.tier {
            PatternTier::Project => PatternScope::Project,
            PatternTier::User => PatternScope::User,
            PatternTier::Builtin => {
                return Err("Built-in patterns cannot be deleted".into());
            }
        };
        let name = p.name.clone();
        if let Some((tier, path)) = p.path.clone().map(|path| (p.tier, path))
            && let Some(lib) = self.library.as_mut()
        {
            let head = lib.head(tier, &name)?;
            lib.command(
                tier,
                poimen_sdk::library::Command::Delete {
                    id: head.id,
                    base: head.revision,
                },
            )?;
            self.clear_checkpoint()?;
            self.reload_patterns(Some(&name))?;
            self.notice = format!("Deleted {}", path.display());
            return Ok(StudioEffect::PatternsChanged);
        }
        let deleted_path = patterns::delete_pattern(&self.config_root, &self.cwd, scope, &name)?;
        self.reload_patterns(Some(&name))?;
        self.notice = format!("Deleted {}", deleted_path.display());
        Ok(StudioEffect::PatternsChanged)
    }

    fn apply_run_form(&mut self, form: &StudioForm) -> Result<StudioEffect, String> {
        let p = self
            .current_pattern()
            .ok_or_else(|| "No pattern selected".to_owned())?;
        if let Some(err) = validate_flow_with_config(&p.flow, &self.config)
            .into_iter()
            .find(|d| d.is_error())
        {
            return Err(format!("Fix {}: {}", err.path, err.message));
        }
        p.flow
            .require_supported_version(poimen_domain::flow::VERSION_V3)?;
        let chosen_task = form.val(0).trim();
        let goal = form.val(1).trim().to_owned();
        let task_uid = if chosen_task == "(custom goal)" || chosen_task.is_empty() {
            None
        } else {
            // Parse leading `#ID`
            let id_str = chosen_task
                .strip_prefix('#')
                .and_then(|s| s.split_whitespace().next());
            id_str.and_then(|id| {
                self.backlog_tasks
                    .iter()
                    .find(|t| t.id.to_string() == id)
                    .map(|t| t.uid.clone())
            })
        };
        if goal.is_empty() && task_uid.is_none() {
            return Err("Provide a goal or pick a backlog task".into());
        }
        if let Some(lib) = &self.library
            && p.path.is_some()
            && (!p.flow.is_event_driven() || p.flow.requires_bindings())
        {
            let head = lib.head(p.tier, &p.name)?;
            let goal = if goal.is_empty() && p.flow.version != poimen_domain::flow::VERSION_V3 {
                self.task_context
                    .as_ref()
                    .map(|t| t.title.clone())
                    .or_else(|| {
                        self.backlog_tasks
                            .iter()
                            .find(|t| Some(&t.uid) == task_uid.as_ref())
                            .map(|t| t.title.clone())
                    })
                    .unwrap_or_default()
            } else {
                goal
            };
            let command = poimen_sdk::library::Command::Start {
                id: head.id,
                revision: head.revision,
                request_id: self.run_request.ok_or("Reopen Run to confirm")?,
                cwd: self.cwd.to_str().ok_or("Invalid project directory")?.into(),
                input_revision: proposal::revision(&format!(
                    "{}\n{goal}",
                    task_uid.as_deref().unwrap_or("")
                )),
                goal,
                task_uid,
                binding_fingerprint: None,
            };
            self.notice = self.launch_saved(command, p.tier)?;
            return Ok(StudioEffect::Stay);
        }
        if p.flow.is_event_driven() || p.flow.version == poimen_domain::flow::VERSION_V3 {
            Ok(StudioEffect::RunEventPattern {
                pattern_name: p.name.clone(),
                flow: Box::new(p.flow.clone()),
                goal,
                task_uid,
            })
        } else {
            Ok(StudioEffect::RunClassicPattern {
                name: p.name.clone(),
                goal,
            })
        }
    }

    /// Render the complete Patterns Studio into `area` (works cleanly at 80×24 and 140×40, Unicode & ASCII).
    pub fn render(&mut self, frame: &mut Frame<'_>, area: Rect, ascii: bool) {
        let border_set = box_border(ascii);
        let accent = if ascii {
            Style::default().add_modifier(Modifier::BOLD)
        } else {
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        };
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
            .border_set(border_set)
            .title(format!(
                " Patterns Studio [{}] {} | b:canvas m:TOML P:assistant v:views | Esc:close ",
                self.view.label(),
                if self.future_run.is_some() {
                    "Future run draft"
                } else if self.dirty {
                    "*UNSAVED*"
                } else {
                    ""
                }
            ));
        let inner = outer.inner(area);
        frame.render_widget(Clear, area);
        frame.render_widget(outer, area);

        if inner.height < 6 || inner.width < 30 {
            return;
        }

        // Top layout: main split + bottom validation/status bar (3 lines).
        let vertical = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(5), Constraint::Length(3)])
            .split(inner);
        let main_area = vertical[0];
        let footer_area = vertical[1];

        // Side-by-side when >= 76 cols (fits both 80x24 and 140x40 cleanly!).
        let gallery_w = if main_area.width >= 110 { 36 } else { 26 };
        let panes = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Length(gallery_w), Constraint::Min(30)])
            .split(main_area);

        if self.view == CanvasView::Proposal {
            if main_area.width >= 110 {
                let limits = Layout::default()
                    .direction(Direction::Horizontal)
                    .constraints([Constraint::Percentage(45), Constraint::Percentage(55)])
                    .split(main_area);
                self.draw_proposal(frame, limits[0]);
                if let Some(p) = self.current_pattern() {
                    let graph = render_diagram(
                        &p.flow,
                        self.selected_node,
                        None,
                        limits[1].width.into(),
                        ascii,
                        &self.node_states,
                    );
                    frame.render_widget(Paragraph::new(graph.lines.join("\n")), limits[1]);
                }
            } else {
                self.draw_proposal(frame, main_area);
            }
        } else if self.view == CanvasView::Spatial && self.focus == StudioFocus::Canvas {
            self.render_canvas(frame, main_area, ascii, accent);
        } else {
            self.render_gallery(frame, panes[0], ascii, accent, sel_style);
            self.render_canvas(frame, panes[1], ascii, accent);
        }
        self.render_footer(frame, footer_area, ascii);

        if let Some(form) = &self.form {
            self.render_form(frame, area, form, ascii, sel_style);
        }
        if let Some(dialog) = &self.binding_dialog {
            frame.render_widget(Clear, area);
            frame.render_widget(
                Paragraph::new(dialog.text.as_str())
                    .wrap(Wrap { trim: false })
                    .scroll((dialog.scroll, 0))
                    .block(
                        Block::default()
                            .borders(Borders::ALL)
                            .border_set(box_border(ascii))
                            .title(" Review bindings | Up/Down scroll | Enter launch | Esc cancel ")
                            .title_bottom(self.notice.as_str()),
                    ),
                area,
            );
        }
    }

    fn render_gallery(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        ascii: bool,
        accent: Style,
        sel_style: Style,
    ) {
        let title = if self.filter.is_empty() {
            format!(
                " Gallery{} ",
                if self.focus == StudioFocus::Gallery {
                    " [focus]"
                } else {
                    ""
                }
            )
        } else {
            format!(" Gallery [/{}] ", self.filter)
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .border_set(box_border(ascii))
            .border_style(if self.focus == StudioFocus::Gallery {
                accent
            } else {
                Style::default()
            })
            .title(title);
        let inner = block.inner(area);
        frame.render_widget(block, area);

        let indices = self.filtered_indices();
        let vis_h = inner.height as usize;
        let offset = if self.selected_pattern >= vis_h && vis_h > 0 {
            self.selected_pattern + 1 - vis_h
        } else {
            0
        };
        let mut lines = Vec::new();
        for (pos, &real_idx) in indices.iter().enumerate().skip(offset).take(vis_h) {
            let p = &self.patterns[real_idx];
            let is_sel = pos == self.selected_pattern;
            let marker = if is_sel { ">" } else { " " };
            let tag = match p.tier {
                PatternTier::Project => "[P]",
                PatternTier::User => "[U]",
                PatternTier::Builtin => "[B]",
            };
            let kind = if p.flow.is_event_driven() { "ev" } else { "dg" };
            let row = format!("{marker}{tag} {} ({kind})", p.name);
            let style = if is_sel { sel_style } else { Style::default() };
            lines.push(Line::from(Span::styled(row, style)));
        }
        if lines.is_empty() {
            lines.push(Line::from(" (no matching patterns)"));
        }
        frame.render_widget(Paragraph::new(lines), inner);
    }

    fn render_canvas(&mut self, frame: &mut Frame<'_>, area: Rect, ascii: bool, accent: Style) {
        let Some(p) = self.current_pattern() else {
            frame.render_widget(Paragraph::new("No pattern selected"), area);
            return;
        };
        let ro = if p.tier == PatternTier::Builtin {
            " [RO]"
        } else {
            ""
        };
        let title = format!(
            " {} ({}, {}){ro}{} ",
            p.name,
            p.tier.as_str(),
            p.flow.kind.unwrap_or(FlowKind::Dag).as_str(),
            if self.focus == StudioFocus::Canvas {
                " [focus]"
            } else {
                ""
            }
        );
        let block = Block::default()
            .borders(Borders::ALL)
            .border_set(box_border(ascii))
            .border_style(if self.focus == StudioFocus::Canvas {
                accent
            } else {
                Style::default()
            })
            .title(title);
        let inner = block.inner(area);
        frame.render_widget(block, area);

        let vis_h = inner.height as usize;
        let rendered: RenderedDiagram = match self.view {
            CanvasView::Diagram => render_diagram(
                &p.flow,
                self.selected_node,
                self.connect_source,
                inner.width as usize,
                ascii,
                &self.node_states,
            ),
            CanvasView::Proposal => return,
            CanvasView::Spatial => {
                let wide = inner.width >= 110;
                let panes = Layout::default()
                    .direction(if wide {
                        Direction::Horizontal
                    } else {
                        Direction::Vertical
                    })
                    .constraints([
                        Constraint::Min(1),
                        Constraint::Length(if wide { 37 } else { 4 }),
                    ])
                    .split(inner);
                let mut fields = vec![Line::from(format!(
                    "{}   [ / ] ports",
                    diagram::label(&p.flow, self.selected_node)
                ))];
                if let Some(n) = p.flow.nodes.get(self.selected_node) {
                    fields.push(Line::from(format!("Role {} | out: {}", n.role, n.output)));
                }
                fields.extend(
                    self.layout
                        .ports(self.selected_node)
                        .skip(self.port_offset)
                        .take(panes[1].height as usize)
                        .map(Line::raw),
                );
                frame.render_widget(Paragraph::new(fields), panes[1]);
                self.viewport.paint(
                    frame,
                    panes[0],
                    &self.layout,
                    self.selected_node,
                    self.connect_source,
                );
                return;
            }
            CanvasView::Tree => {
                render_tree(&p.flow, self.selected_node, self.connect_source, ascii)
            }
            CanvasView::Guide => {
                let mut lines = Vec::new();
                lines.push(format!("Name:        {}", p.name));
                lines.push(format!("Tier:        {}", p.tier.as_str()));
                if let Some(id) = self.library_revision() {
                    lines.push(format!("Revision: {id}"));
                } else if let Some(draft) = &self.draft {
                    lines.push(format!(
                        "Source revision: {}",
                        &proposal::revision(&draft.base)[..12]
                    ));
                }
                if let Some(lib) = &self.library {
                    lines.push(lib.binding_status(&p.flow, &self.config));
                }
                if p.flow.version == poimen_domain::flow::VERSION_V3
                    && let Ok(plan) = patterns::compile_relationship_plan(&p.flow, &self.config)
                {
                    lines.push(format!(
                        "Compiled: {} agents, {} reports, {} consultations",
                        plan.activation.len(),
                        plan.reports.len(),
                        plan.consultations.len()
                    ));
                }
                lines.push(format!(
                    "Kind:        {}",
                    p.flow.kind.unwrap_or(FlowKind::Dag).as_str()
                ));
                lines.push(format!("Coordinator: {}", p.flow.coordinator));
                lines.push(format!(
                    "Last run: {}",
                    self.library
                        .as_ref()
                        .and_then(|lib| lib.head(p.tier, &p.name).ok())
                        .and_then(|entry| self.last_used.get(&entry.id.to_string()))
                        .or_else(|| self.last_used.get(&p.name))
                        .map(|ms| format!("{ms} ms UTC"))
                        .unwrap_or_else(|| "none in recent workspace runs".into())
                ));
                for diag in self.diagnostics.iter().filter(|d| d.is_error()) {
                    lines.push(format!("{}: {}", diag.path, diag.message));
                }
                if let Some(path) = &p.path {
                    lines.push(format!("Path:        {}", path.display()));
                } else {
                    lines.push("Path:        <built-in read-only>".into());
                }
                lines.push(String::new());
                lines.push(format!(
                    "Summary: {}",
                    p.flow.summary.as_deref().unwrap_or("(none)")
                ));
                lines.push(format!(
                    "When to use: {}",
                    p.flow.when_to_use.as_deref().unwrap_or("(none)")
                ));
                if let Some(ex) = &p.flow.example {
                    lines.push(format!("Example: {ex}"));
                }
                lines.push(String::new());
                lines.push(format!(
                    "Nodes ({}): {}",
                    p.flow.nodes.len(),
                    p.flow
                        .nodes
                        .iter()
                        .map(|n| format!("{}[{}]", n.id, n.role))
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
                lines.push(format!(
                    "Topics ({}): {}",
                    p.flow.topics.len(),
                    p.flow
                        .topics
                        .iter()
                        .map(|t| format!("#{}", t.name))
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
                RenderedDiagram {
                    lines,
                    selected_row_range: None,
                }
            }
            CanvasView::Toml => {
                self.render_source(frame, inner);
                return;
            }
        };

        // Auto-scroll in 80x24 so the selected node box stays inside the visible window!
        if let Some((sel_start, sel_end)) = rendered.selected_row_range
            && vis_h > 0
        {
            if sel_start < self.scroll_y {
                self.scroll_y = sel_start;
            } else if sel_end >= self.scroll_y + vis_h {
                self.scroll_y = sel_end + 1 - vis_h;
            }
        }
        let max_scroll = rendered.lines.len().saturating_sub(vis_h);
        self.scroll_y = self.scroll_y.min(max_scroll);

        let visible: Vec<Line<'_>> = rendered
            .lines
            .iter()
            .skip(self.scroll_y)
            .take(vis_h)
            .map(|l| Line::from(l.as_str()))
            .collect();
        frame.render_widget(Paragraph::new(visible), inner);
    }

    fn render_footer(&self, frame: &mut Frame<'_>, area: Rect, ascii: bool) {
        let errs: Vec<&Diagnostic> = self.diagnostics.iter().filter(|d| d.is_error()).collect();
        let warns: Vec<&Diagnostic> = self.diagnostics.iter().filter(|d| !d.is_error()).collect();

        let suffix = if self.notice.is_empty() {
            String::new()
        } else {
            format!(" | {}", self.notice)
        };
        let diag_line = if let Some(error) = self.draft.as_ref().and_then(draft::Draft::error) {
            Line::from(format!("Stale preview: {error}"))
        } else if let Some(first) = errs.first() {
            let style = if ascii {
                Style::default().add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
            };
            Line::from(Span::styled(
                format!(
                    "ERR ({}) {}: {}{suffix}",
                    errs.len(),
                    first.path,
                    first.message
                ),
                style,
            ))
        } else if let Some(first) = warns.first() {
            let style = if ascii {
                Style::default()
            } else {
                Style::default().fg(Color::Yellow)
            };
            Line::from(Span::styled(
                format!(
                    "WARN ({}) {}: {}{suffix}",
                    warns.len(),
                    first.path,
                    first.message
                ),
                style,
            ))
        } else if !self.notice.is_empty() {
            Line::from(format!("Valid: 0 errors, 0 warnings | {}", self.notice))
        } else {
            Line::from("Valid: 0 errors, 0 warnings")
        };

        let keys = if self.focus == StudioFocus::Gallery && self.view != CanvasView::Proposal {
            "j/k:pick /:find g:details y:copy n:rename R:restore D:delete w:save b:canvas"
        } else if self.view == CanvasView::Proposal {
            "P:compose  PgUp/Dn:review  S:send reviewed context  A:apply diff  w:save"
        } else if self.view == CanvasView::Spatial {
            "j/k:select arrows:pan Shift-arrows:move +/-:zoom f:fit c:wire M:source"
        } else if self.view == CanvasView::Toml {
            "i:edit TOML  Esc:finish typing  Ctrl-z:undo  Ctrl-y:redo  m:graph  w:save"
        } else {
            "hjkl:nav a:agent T:topic c:connect x:del s:start e:edit N:new y:dup w:save D:delete r:run"
        };
        let path_hint = self
            .current_pattern()
            .and_then(|p| p.path.as_ref())
            .map(|p| format!("Path: {}", p.display()))
            .unwrap_or_else(|| "Path: built-in (read-only)".into());

        frame.render_widget(
            Paragraph::new(vec![diag_line, Line::from(path_hint), Line::from(keys)]),
            area,
        );
    }

    fn render_form(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        form: &StudioForm,
        ascii: bool,
        sel_style: Style,
    ) {
        let w = area.width.min(96);
        let h = area.height.min(18);
        let rect = Rect::new(
            area.x + (area.width.saturating_sub(w)) / 2,
            area.y + (area.height.saturating_sub(h)) / 2,
            w,
            h,
        );
        frame.render_widget(Clear, rect);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_set(box_border(ascii))
            .title(format!(" {} ", form.title));
        let inner = block.inner(rect);
        frame.render_widget(block, rect);

        let mut lines = Vec::new();
        if let Some(prompt) = &form.confirm_prompt {
            lines.push(Line::from(prompt.as_str()));
            lines.push(Line::from("Enter/y: confirm   Esc/n: cancel"));
        } else {
            for (i, field) in form.fields.iter().enumerate() {
                let is_sel = i == form.selected;
                let marker = if is_sel { ">" } else { " " };
                let val_preview = if field.value.len() > 36 {
                    format!("{}...", field.value.chars().take(33).collect::<String>())
                } else {
                    field.value.clone()
                };
                let text = format!("{marker} {:<15}: {}", field.label, val_preview);
                lines.push(Line::from(Span::styled(
                    text,
                    if is_sel { sel_style } else { Style::default() },
                )));
            }
            if let Some(f) = form.fields.get(form.selected) {
                lines.push(Line::from(format!("Hint: {}", f.hint)));
            }
            if let Some(path) = form.target_path_preview(&self.config_root, &self.cwd) {
                lines.push(Line::from(format!("Target: {}", path.display())));
            }
            lines.push(Line::from(
                "Tab/Arrows:move  Enter/Ctrl-s:submit  Esc:cancel",
            ));
        }
        if let Some(err) = &form.error {
            lines.push(Line::from(format!("Error: {err}")));
        }
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
    }
}

/// Helper to compute exact path preview for tests/callers.
pub fn preview_target_path(
    config_root: &Path,
    cwd: &Path,
    scope: PatternScope,
    name: &str,
) -> PathBuf {
    scope.dir(config_root, cwd).join(format!("{name}.toml"))
}
