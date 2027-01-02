//! Interactive Roles, Skills, and Spawn-with-Skills Studio for `poimen tui` (#557).
//!
//! Covers:
//! - `+ nuevo rol…` in every role selector (Roles tab, Spawn tab, Patterns agent form) returning
//!   with the newly created role selected.
//! - Role editor: installed/configured vendor & model, fallback, `must_differ_from`, worktree,
//!   permission ceiling, prompt in `$EDITOR`, interactive skill checkboxes, and pre-save usage
//!   impact (live agents + patterns).
//! - Skill editor: create from template with validated YAML front matter, edit in `$EDITOR`,
//!   markdown preview, precedence explanation (`project > user > built-in`), toggle global /
//!   disabled, assign to roles with checkboxes, and restore built-in.
//! - Per-agent skill picker when spawning an agent (role skills pre-checked, toggle per launch).
//! - Post-save notice listing live agents using the role/skill (`takes_effect: next_start`, #550).
//! - Project security preserved via `upsert_project_roles`: projects cannot define vendors or
//!   widen permissions.

use crate::patterns_studio::forms::{FormAction, FormField, NEW_ROLE_OPTION};
use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use poimen_config::patterns::resolve_all_patterns;
use poimen_config::skills::explain_skills;
use poimen_config::{
    Config, PermissionCeiling, RoleResourceTier, RoleSpec, SkillDoc, SkillTier, builtin_skills,
    create_skill_file, delete_role_in_toml, load_skill_catalog, mutate_role_skill_in_toml,
    mutate_skills_list_in_toml, project_skills_dir, reset_or_delete_skill_dir, save_skill_markdown,
    upsert_project_roles, upsert_role_in_toml, user_skills_dir, validate_slug,
};
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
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
pub enum StudioTab {
    Roles,
    Skills,
    Spawn,
}

impl StudioTab {
    pub fn label(self) -> &'static str {
        match self {
            Self::Roles => "Roles",
            Self::Skills => "Skills",
            Self::Spawn => "Spawn Agent",
        }
    }
}

/// Live agent snapshot passed by the TUI so role/skill editors can show impact & `#550` notices.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveAgentRef {
    pub name: String,
    pub role: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RolesSkillsEffect {
    Stay,
    Close,
    /// Open external `$EDITOR` for a role prompt or skill `SKILL.md`.
    OpenEditor {
        initial: String,
        suffix: &'static str,
    },
    /// Config/skills mutated on disk; host should reload active config.
    ConfigChanged,
    /// Returned when opened via `+ nuevo rol…` from an external role selector (e.g. PatternsStudio).
    RoleCreatedReturn {
        role_name: String,
    },
    /// Launch a new agent with the selected role, per-agent skill overrides, and optional task.
    SpawnAgent {
        role: String,
        skill_overrides: BTreeMap<String, bool>,
        task: String,
    },
}

#[derive(Clone, Debug)]
enum ActiveDialog {
    RoleForm {
        is_new: bool,
        return_after_save: bool,
        fields: Vec<FormField>,
        selected: usize,
        usage_summary: String,
        error: Option<String>,
    },
    RoleSkillsChecklist {
        role_name: String,
        scope: String,
        items: Vec<(String, bool)>,
        selected: usize,
        error: Option<String>,
    },
    NewSkillForm {
        fields: Vec<FormField>,
        selected: usize,
        error: Option<String>,
    },
    SkillAssignRoles {
        skill_name: String,
        items: Vec<(String, bool)>,
        selected: usize,
        error: Option<String>,
    },
    ConfirmDeleteRole {
        role_name: String,
    },
}

#[derive(Clone, Copy, Debug)]
enum EditorTarget {
    RolePromptField(usize),
    SkillFile { scope_project: bool },
}

pub struct RolesSkillsStudio {
    pub config_root: PathBuf,
    pub cwd: PathBuf,
    pub config: Config,
    pub tab: StudioTab,
    pub roles: Vec<String>,
    pub skills: Vec<SkillDoc>,
    pub live_agents: Vec<LiveAgentRef>,
    pub selected_role: usize,
    pub selected_skill: usize,
    pub scroll_y: usize,
    /// Spawn-tab state: role selector index (`roles.len()` == `+ nuevo rol…`), skill checkboxes, task text.
    pub spawn_role_idx: usize,
    pub spawn_skills: Vec<(String, bool, bool)>, // (skill_name, default_from_role, checked)
    pub spawn_focus: usize,                      // 0=role, 1=skills, 2=task
    pub spawn_skill_cursor: usize,
    pub spawn_task: String,
    dialog: Option<ActiveDialog>,
    editor_target: Option<EditorTarget>,
    last_list_area: Cell<Rect>,
    last_list_offset: Cell<usize>,
    pub notice: String,
}

impl RolesSkillsStudio {
    pub fn open(
        tab: StudioTab,
        config_root: &Path,
        cwd: &Path,
        config: &Config,
        live_agents: Vec<LiveAgentRef>,
    ) -> Result<Self, String> {
        let mut s = Self {
            config_root: config_root.to_path_buf(),
            cwd: cwd.to_path_buf(),
            config: config.clone(),
            tab,
            roles: Vec::new(),
            skills: Vec::new(),
            live_agents,
            selected_role: 0,
            selected_skill: 0,
            scroll_y: 0,
            spawn_role_idx: 0,
            spawn_skills: Vec::new(),
            spawn_focus: 0,
            spawn_skill_cursor: 0,
            spawn_task: String::new(),
            dialog: None,
            editor_target: None,
            last_list_area: Cell::new(Rect::default()),
            last_list_offset: Cell::new(0),
            notice: String::new(),
        };
        s.reload(config)?;
        s.sync_spawn_skills_for_current_role();
        Ok(s)
    }

    /// Open directly in the `+ nuevo rol…` modal, returning `RoleCreatedReturn` upon save.
    pub fn open_new_role_modal(
        config_root: &Path,
        cwd: &Path,
        config: &Config,
        live_agents: Vec<LiveAgentRef>,
    ) -> Result<Self, String> {
        let mut s = Self::open(StudioTab::Roles, config_root, cwd, config, live_agents)?;
        s.open_role_form(None, true);
        Ok(s)
    }

    pub fn reload(&mut self, config: &Config) -> Result<(), String> {
        self.config = config.clone();
        self.roles = self.config.roles.keys().cloned().collect();
        let catalog = load_skill_catalog(
            Some(&user_skills_dir(&self.config_root)),
            Some(&project_skills_dir(&self.cwd)),
            &self.config.skills,
        )?;
        self.skills = catalog.into_values().collect();
        // Roles list has `roles.len() + 1` rows (last row is `+ nuevo rol…`).
        self.selected_role = self.selected_role.min(self.roles.len());
        self.selected_skill = self.selected_skill.min(self.skills.len().saturating_sub(1));
        self.spawn_role_idx = self.spawn_role_idx.min(self.roles.len());
        Ok(())
    }

    pub fn user_config_path(&self) -> PathBuf {
        self.config_root.join("config.toml")
    }

    pub fn project_config_path(&self) -> PathBuf {
        self.cwd.join(".poimen/config.toml")
    }

    fn reload_from_disk(&mut self) -> Result<(), String> {
        let proj = self.project_config_path();
        let proj_opt = proj.exists().then_some(proj.as_path());
        let uid = poimen_daemon::current_uid().unwrap_or(0);
        let loaded =
            poimen_config::load(&self.config_root, proj_opt, uid).map_err(|e| e.to_string())?;
        self.reload(&loaded.config)
    }

    pub fn live_agents_using_role(&self, role_name: &str) -> Vec<String> {
        self.live_agents
            .iter()
            .filter(|a| a.role == role_name)
            .map(|a| a.name.clone())
            .collect()
    }

    pub fn live_agents_using_skill(&self, skill_name: &str) -> Vec<String> {
        let catalog: BTreeMap<String, SkillDoc> = self
            .skills
            .iter()
            .cloned()
            .map(|d| (d.name.clone(), d))
            .collect();
        self.live_agents
            .iter()
            .filter(|a| {
                self.config.roles.get(&a.role).is_some_and(|role| {
                    explain_skills(role, &catalog, &self.config.skills, Some(&self.cwd))
                        .iter()
                        .any(|(d, _)| d.name == skill_name)
                })
            })
            .map(|a| format!("{}[{}]", a.name, a.role))
            .collect()
    }

    pub fn patterns_using_role(&self, role_name: &str) -> Vec<String> {
        let mut names = Vec::new();
        if let Ok(all) = resolve_all_patterns(&self.config_root, &self.cwd) {
            for p in all {
                if p.flow.nodes.iter().any(|n| n.role == role_name) {
                    names.push(p.name);
                }
            }
        }
        names
    }

    fn next_start_notice(subject: &str, live: &[String]) -> String {
        if live.is_empty() {
            format!("Saved {subject} (takes_effect: next_start; 0 live agents affected)")
        } else {
            format!(
                "Saved {subject} — live agents using it ({}): {} — takes effect on next start (next_start)",
                live.len(),
                live.join(", ")
            )
        }
    }

    fn vendor_choices(&self) -> Vec<String> {
        let mut installed = Vec::new();
        let mut other = Vec::new();
        for (name, spec) in &self.config.vendors {
            if spec.available() {
                installed.push(name.clone());
            } else {
                other.push(name.clone());
            }
        }
        installed.extend(other);
        if installed.is_empty() {
            installed.push("claude".into());
        }
        installed
    }

    pub fn sync_spawn_skills_for_current_role(&mut self) {
        self.spawn_skills.clear();
        let Some(role_name) = self.roles.get(self.spawn_role_idx) else {
            return;
        };
        let Some(role) = self.config.roles.get(role_name) else {
            return;
        };
        let catalog: BTreeMap<String, SkillDoc> = self
            .skills
            .iter()
            .cloned()
            .map(|d| (d.name.clone(), d))
            .collect();
        let active: BTreeSet<String> =
            explain_skills(role, &catalog, &self.config.skills, Some(&self.cwd))
                .into_iter()
                .map(|(d, _)| d.name)
                .collect();
        for doc in &self.skills {
            if doc.is_disabled {
                continue;
            }
            let default_on = active.contains(&doc.name);
            self.spawn_skills
                .push((doc.name.clone(), default_on, default_on));
        }
        self.spawn_skill_cursor = 0;
    }

    fn open_role_form(&mut self, existing_name: Option<&str>, return_after_save: bool) {
        let vendors = self.vendor_choices();
        let ceilings = vec![
            PermissionCeiling::Deny.as_str().to_owned(),
            PermissionCeiling::Ask.as_str().to_owned(),
            PermissionCeiling::Edit.as_str().to_owned(),
            PermissionCeiling::Full.as_str().to_owned(),
        ];
        let mut diff_opts = vec![String::new()];
        diff_opts.extend(self.roles.iter().cloned());

        let (is_new, role, usage_summary) = match existing_name
            .and_then(|n| self.config.roles.get(n))
        {
            Some(r) => {
                let live = self.live_agents_using_role(&r.name);
                let pats = self.patterns_using_role(&r.name);
                let summary = format!(
                    "Used by {} live agent(s) [{}] & {} pattern(s) [{}]",
                    live.len(),
                    if live.is_empty() {
                        "none".into()
                    } else {
                        live.join(", ")
                    },
                    pats.len(),
                    if pats.is_empty() {
                        "none".into()
                    } else {
                        pats.join(", ")
                    }
                );
                (false, r.clone(), summary)
            }
            None => {
                let default_vendor = vendors.first().cloned().unwrap_or_else(|| "claude".into());
                let r = RoleSpec {
                    name: String::new(),
                    vendor: default_vendor,
                    model: None,
                    fallback: Vec::new(),
                    must_differ_from: None,
                    worktree: true,
                    can_spawn: false,
                    resource_role: RoleResourceTier::Worker,
                    permission_ceiling: PermissionCeiling::Edit,
                    read_only_default: false,
                    required_capabilities: Vec::new(),
                    skills: Vec::new(),
                    prompt: Some("Focus on concise, verifiable changes.".into()),
                    builtin: false,
                };
                (true, r, "New role (not yet referenced)".into())
            }
        };

        let fields = vec![
            FormField::choice(
                "Scope",
                "user",
                vec!["user".into(), "project".into()],
                "Project cannot define vendors or widen permissions",
            ),
            FormField::text("Role name", role.name.clone(), "Lowercase slug"),
            FormField::choice("Vendor", role.vendor.clone(), vendors, "←/→ cycle vendors"),
            FormField::text(
                "Model",
                role.model.clone().unwrap_or_default(),
                "Blank = vendor default",
            ),
            FormField::text(
                "Fallback",
                role.fallback.join(", "),
                "Comma-separated fallback vendors",
            ),
            FormField::choice(
                "Must differ",
                role.must_differ_from.clone().unwrap_or_default(),
                diff_opts,
                "Role whose vendor must differ (or blank)",
            ),
            FormField::boolean(
                "Worktree",
                role.worktree,
                "Space/←/→ isolate in git worktree",
            ),
            FormField::choice(
                "Ceiling",
                role.permission_ceiling.as_str(),
                ceilings,
                "deny | ask | edit | full",
            ),
            FormField::boolean(
                "Read-only",
                role.read_only_default,
                "Default read-only mode",
            ),
            FormField::text(
                "Skills",
                role.skills.join(", "),
                "Comma-separated (or use 'k' checklist)",
            ),
            FormField::long_text(
                "Prompt",
                role.prompt.clone().unwrap_or_default(),
                "Ctrl-e opens multi-line prompt in $EDITOR",
            ),
        ];

        self.dialog = Some(ActiveDialog::RoleForm {
            is_new,
            return_after_save,
            fields,
            selected: if is_new { 1 } else { 2 },
            usage_summary,
            error: None,
        });
    }

    fn open_role_skills_checklist(&mut self, role_name: &str) {
        let Some(role) = self.config.roles.get(role_name) else {
            return;
        };
        let attached: BTreeSet<&str> = role.skills.iter().map(String::as_str).collect();
        let items: Vec<(String, bool)> = self
            .skills
            .iter()
            .map(|d| (d.name.clone(), attached.contains(d.name.as_str())))
            .collect();
        self.dialog = Some(ActiveDialog::RoleSkillsChecklist {
            role_name: role_name.to_owned(),
            scope: "user".into(),
            items,
            selected: 0,
            error: None,
        });
    }

    fn open_new_skill_form(&mut self) {
        let fields = vec![
            FormField::choice(
                "Scope",
                "user",
                vec!["user".into(), "project".into()],
                "←/→ user or project skills dir",
            ),
            FormField::text("Skill name", "", "Lowercase slug"),
            FormField::text(
                "Description",
                "Use when applying this workflow.",
                "Single-line YAML front matter description",
            ),
        ];
        self.dialog = Some(ActiveDialog::NewSkillForm {
            fields,
            selected: 1,
            error: None,
        });
    }

    fn open_skill_assign_roles(&mut self, skill_name: &str) {
        let items: Vec<(String, bool)> = self
            .roles
            .iter()
            .map(|r| {
                let has = self
                    .config
                    .roles
                    .get(r)
                    .is_some_and(|spec| spec.skills.iter().any(|s| s == skill_name));
                (r.clone(), has)
            })
            .collect();
        self.dialog = Some(ActiveDialog::SkillAssignRoles {
            skill_name: skill_name.to_owned(),
            items,
            selected: 0,
            error: None,
        });
    }

    /// Apply text returned from `$EDITOR` (either role prompt or full `SKILL.md` with front matter).
    pub fn apply_editor_result(&mut self, content: String) -> RolesSkillsEffect {
        let Some(target) = self.editor_target.take() else {
            return RolesSkillsEffect::Stay;
        };
        match target {
            EditorTarget::RolePromptField(field_idx) => {
                if let Some(ActiveDialog::RoleForm { fields, .. }) = self.dialog.as_mut()
                    && let Some(f) = fields.get_mut(field_idx)
                {
                    f.value = content.trim_end().to_owned();
                    self.notice = "Updated role prompt from $EDITOR".into();
                }
                RolesSkillsEffect::Stay
            }
            EditorTarget::SkillFile { scope_project } => {
                let Some(skill) = self.skills.get(self.selected_skill).cloned() else {
                    return RolesSkillsEffect::Stay;
                };
                let dir = if scope_project {
                    project_skills_dir(&self.cwd)
                } else {
                    user_skills_dir(&self.config_root)
                };
                match save_skill_markdown(&dir, &skill.name, &content, true) {
                    Ok(_) => {
                        let live = self.live_agents_using_skill(&skill.name);
                        let _ = self.reload_from_disk();
                        self.notice =
                            Self::next_start_notice(&format!("skill '{}'", skill.name), &live);
                        RolesSkillsEffect::ConfigChanged
                    }
                    Err(e) => {
                        self.notice = format!("Invalid SKILL.md front matter or content: {e}");
                        RolesSkillsEffect::Stay
                    }
                }
            }
        }
    }

    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> RolesSkillsEffect {
        if self.dialog.is_some() {
            return RolesSkillsEffect::Stay;
        }
        match mouse.kind {
            MouseEventKind::ScrollDown => match self.tab {
                StudioTab::Roles => {
                    if self.selected_role < self.roles.len() {
                        self.selected_role += 1;
                        self.scroll_y = 0;
                    }
                }
                StudioTab::Skills => {
                    if self.selected_skill + 1 < self.skills.len() {
                        self.selected_skill += 1;
                        self.scroll_y = 0;
                    }
                }
                StudioTab::Spawn => {
                    if self.spawn_skill_cursor + 1 < self.spawn_skills.len() {
                        self.spawn_skill_cursor += 1;
                    }
                }
            },
            MouseEventKind::ScrollUp => match self.tab {
                StudioTab::Roles => {
                    self.selected_role = self.selected_role.saturating_sub(1);
                    self.scroll_y = 0;
                }
                StudioTab::Skills => {
                    self.selected_skill = self.selected_skill.saturating_sub(1);
                    self.scroll_y = 0;
                }
                StudioTab::Spawn => {
                    self.spawn_skill_cursor = self.spawn_skill_cursor.saturating_sub(1);
                }
            },
            MouseEventKind::Down(MouseButton::Left) => {
                let area = self.last_list_area.get();
                if area.width > 0
                    && area.height > 0
                    && mouse.column >= area.x
                    && mouse.column < area.x + area.width
                    && mouse.row >= area.y
                    && mouse.row < area.y + area.height
                {
                    let idx = self.last_list_offset.get() + (mouse.row - area.y) as usize;
                    match self.tab {
                        StudioTab::Skills if idx < self.skills.len() => {
                            self.selected_skill = idx;
                            self.scroll_y = 0;
                            return self.toggle_selected_skill_global();
                        }
                        StudioTab::Roles if idx <= self.roles.len() => {
                            self.selected_role = idx;
                            self.scroll_y = 0;
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        RolesSkillsEffect::Stay
    }

    fn toggle_selected_skill_global(&mut self) -> RolesSkillsEffect {
        if let Some(doc) = self.skills.get(self.selected_skill).cloned() {
            let next_global = !doc.is_global;
            match mutate_skills_list_in_toml(
                &self.user_config_path(),
                "global",
                &doc.name,
                next_global,
            ) {
                Ok(_) => {
                    let live = self.live_agents_using_skill(&doc.name);
                    let _ = self.reload_from_disk();
                    self.notice = Self::next_start_notice(
                        &format!("skill {:?} global={next_global}", doc.name),
                        &live,
                    );
                    return RolesSkillsEffect::ConfigChanged;
                }
                Err(e) => self.notice = format!("Failed toggling global: {e}"),
            }
        }
        RolesSkillsEffect::Stay
    }

    /// Whether top-level overlay switch shortcuts (`M`, `P`, `T`, `G`, `?`) can jump away cleanly.
    pub fn accepts_nav_switch(&self) -> bool {
        self.dialog.is_none() && !(self.tab == StudioTab::Spawn && self.spawn_focus == 2)
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> RolesSkillsEffect {
        if key.kind == KeyEventKind::Release {
            return RolesSkillsEffect::Stay;
        }
        self.notice.clear();

        if self.dialog.is_some() {
            return self.handle_dialog_key(key);
        }

        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return RolesSkillsEffect::Close,
            KeyCode::Char('1') | KeyCode::Char('R') if self.accepts_nav_switch() => {
                self.tab = StudioTab::Roles;
                self.scroll_y = 0;
                return RolesSkillsEffect::Stay;
            }
            KeyCode::Char('2') | KeyCode::Char('S') if self.accepts_nav_switch() => {
                self.tab = StudioTab::Skills;
                self.scroll_y = 0;
                return RolesSkillsEffect::Stay;
            }
            KeyCode::Char('3') if self.accepts_nav_switch() => {
                self.tab = StudioTab::Spawn;
                self.sync_spawn_skills_for_current_role();
                return RolesSkillsEffect::Stay;
            }
            _ => {}
        }

        match self.tab {
            StudioTab::Roles => self.handle_roles_key(key),
            StudioTab::Skills => self.handle_skills_key(key),
            StudioTab::Spawn => self.handle_spawn_key(key),
        }
    }

    fn handle_roles_key(&mut self, key: KeyEvent) -> RolesSkillsEffect {
        let total = self.roles.len() + 1; // +1 for `+ nuevo rol…`
        match key.code {
            KeyCode::Down | KeyCode::Char('j') => {
                if self.selected_role + 1 < total {
                    self.selected_role += 1;
                    self.scroll_y = 0;
                }
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.selected_role = self.selected_role.saturating_sub(1);
                self.scroll_y = 0;
            }
            KeyCode::Char('n') => {
                self.open_role_form(None, false);
            }
            KeyCode::Enter => {
                if self.selected_role == self.roles.len() {
                    self.open_role_form(None, false);
                } else {
                    self.spawn_role_idx = self.selected_role;
                    self.sync_spawn_skills_for_current_role();
                    self.tab = StudioTab::Spawn;
                }
            }
            KeyCode::Char('e') => {
                if let Some(name) = self.roles.get(self.selected_role).cloned() {
                    self.open_role_form(Some(&name), false);
                } else {
                    self.open_role_form(None, false);
                }
            }
            KeyCode::Char('c') => {
                if let Some(name) = self.roles.get(self.selected_role).cloned() {
                    self.open_role_skills_checklist(&name);
                }
            }
            KeyCode::Char('s') => {
                if self.selected_role < self.roles.len() {
                    self.spawn_role_idx = self.selected_role;
                    self.sync_spawn_skills_for_current_role();
                    self.tab = StudioTab::Spawn;
                }
            }
            KeyCode::Char('d') | KeyCode::Char('D') => {
                if let Some(name) = self.roles.get(self.selected_role).cloned() {
                    self.dialog = Some(ActiveDialog::ConfirmDeleteRole { role_name: name });
                }
            }
            _ => {}
        }
        RolesSkillsEffect::Stay
    }

    fn handle_skills_key(&mut self, key: KeyEvent) -> RolesSkillsEffect {
        let total = self.skills.len();
        match key.code {
            KeyCode::Down | KeyCode::Char('j') => {
                if self.selected_skill + 1 < total {
                    self.selected_skill += 1;
                    self.scroll_y = 0;
                }
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.selected_skill = self.selected_skill.saturating_sub(1);
                self.scroll_y = 0;
            }
            KeyCode::PageDown | KeyCode::Char('J') => {
                self.scroll_y = self.scroll_y.saturating_add(5);
            }
            KeyCode::PageUp | KeyCode::Char('K') => {
                self.scroll_y = self.scroll_y.saturating_sub(5);
            }
            KeyCode::Char('n') => self.open_new_skill_form(),
            KeyCode::Char('e') | KeyCode::Enter => {
                if let Some(doc) = self.skills.get(self.selected_skill) {
                    let scope_project = doc.tier == SkillTier::Project;
                    self.editor_target = Some(EditorTarget::SkillFile { scope_project });
                    return RolesSkillsEffect::OpenEditor {
                        initial: doc.to_markdown(),
                        suffix: "SKILL.md",
                    };
                }
            }
            KeyCode::Char('g') => return self.toggle_selected_skill_global(),
            KeyCode::Char('d') => {
                if let Some(doc) = self.skills.get(self.selected_skill).cloned() {
                    let next_disabled = !doc.is_disabled;
                    match mutate_skills_list_in_toml(
                        &self.user_config_path(),
                        "disabled",
                        &doc.name,
                        next_disabled,
                    ) {
                        Ok(_) => {
                            let live = self.live_agents_using_skill(&doc.name);
                            let _ = self.reload_from_disk();
                            self.notice = Self::next_start_notice(
                                &format!("skill '{}' disabled={next_disabled}", doc.name),
                                &live,
                            );
                            return RolesSkillsEffect::ConfigChanged;
                        }
                        Err(e) => self.notice = format!("Failed toggling disabled: {e}"),
                    }
                }
            }
            KeyCode::Char('a') => {
                if let Some(doc) = self.skills.get(self.selected_skill).cloned() {
                    self.open_skill_assign_roles(&doc.name);
                }
            }
            KeyCode::Char('r') => {
                if let Some(doc) = self.skills.get(self.selected_skill).cloned() {
                    let is_builtin = builtin_skills().contains_key(&doc.name);
                    if !is_builtin {
                        self.notice = format!("'{}' is not a built-in skill to restore", doc.name);
                        return RolesSkillsEffect::Stay;
                    }
                    let u =
                        reset_or_delete_skill_dir(&user_skills_dir(&self.config_root), &doc.name)
                            .unwrap_or(false);
                    let p = reset_or_delete_skill_dir(&project_skills_dir(&self.cwd), &doc.name)
                        .unwrap_or(false);
                    if u || p {
                        let live = self.live_agents_using_skill(&doc.name);
                        let _ = self.reload_from_disk();
                        self.notice = Self::next_start_notice(
                            &format!("restored built-in skill '{}'", doc.name),
                            &live,
                        );
                        return RolesSkillsEffect::ConfigChanged;
                    } else {
                        self.notice = format!("'{}' already uses built-in version", doc.name);
                    }
                }
            }
            _ => {}
        }
        RolesSkillsEffect::Stay
    }

    fn handle_spawn_key(&mut self, key: KeyEvent) -> RolesSkillsEffect {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && matches!(key.code, KeyCode::Char('s') | KeyCode::Char('S')) {
            return self.submit_spawn();
        }
        match key.code {
            KeyCode::Tab => {
                self.spawn_focus = (self.spawn_focus + 1) % 3;
            }
            KeyCode::BackTab => {
                self.spawn_focus = (self.spawn_focus + 2) % 3;
            }
            KeyCode::Left | KeyCode::Char('h') if self.spawn_focus == 0 => {
                let total = self.roles.len() + 1;
                self.spawn_role_idx = (self.spawn_role_idx + total - 1) % total;
                self.sync_spawn_skills_for_current_role();
            }
            KeyCode::Right | KeyCode::Char('l') if self.spawn_focus == 0 => {
                let total = self.roles.len() + 1;
                self.spawn_role_idx = (self.spawn_role_idx + 1) % total;
                self.sync_spawn_skills_for_current_role();
            }
            KeyCode::Down | KeyCode::Char('j') if self.spawn_focus == 1 => {
                if self.spawn_skill_cursor + 1 < self.spawn_skills.len() {
                    self.spawn_skill_cursor += 1;
                }
            }
            KeyCode::Up | KeyCode::Char('k') if self.spawn_focus == 1 => {
                self.spawn_skill_cursor = self.spawn_skill_cursor.saturating_sub(1);
            }
            KeyCode::Char(' ') if self.spawn_focus == 1 => {
                if let Some(entry) = self.spawn_skills.get_mut(self.spawn_skill_cursor) {
                    entry.2 = !entry.2;
                }
            }
            KeyCode::Enter => {
                if self.spawn_focus == 0 && self.spawn_role_idx == self.roles.len() {
                    // User chose `+ nuevo rol…` in the Spawn selector -> create and return here!
                    self.open_role_form(None, false);
                    return RolesSkillsEffect::Stay;
                }
                return self.submit_spawn();
            }
            KeyCode::Backspace if self.spawn_focus == 2 => {
                self.spawn_task.pop();
            }
            KeyCode::Char(c) if self.spawn_focus == 2 && !ctrl => {
                self.spawn_task.push(c);
            }
            _ => {}
        }
        RolesSkillsEffect::Stay
    }

    fn submit_spawn(&mut self) -> RolesSkillsEffect {
        let Some(role) = self.roles.get(self.spawn_role_idx).cloned() else {
            self.open_role_form(None, false);
            return RolesSkillsEffect::Stay;
        };
        let mut overrides = BTreeMap::new();
        for (name, default_on, checked) in &self.spawn_skills {
            if *checked != *default_on {
                overrides.insert(name.clone(), *checked);
            }
        }
        RolesSkillsEffect::SpawnAgent {
            role,
            skill_overrides: overrides,
            task: self.spawn_task.trim().to_owned(),
        }
    }

    fn handle_dialog_key(&mut self, key: KeyEvent) -> RolesSkillsEffect {
        let dialog = self.dialog.take();
        let Some(mut dialog) = dialog else {
            return RolesSkillsEffect::Stay;
        };
        match &mut dialog {
            ActiveDialog::RoleForm {
                is_new,
                return_after_save,
                fields,
                selected,
                error,
                ..
            } => {
                let mut temp = crate::patterns_studio::forms::StudioForm {
                    kind: crate::patterns_studio::forms::FormKind::Filter,
                    title: String::new(),
                    fields: fields.clone(),
                    selected: *selected,
                    error: error.clone(),
                    confirm_prompt: None,
                };
                let act = temp.handle_key(key);
                *fields = temp.fields;
                *selected = temp.selected;
                *error = None;
                match act {
                    FormAction::Cancel => return RolesSkillsEffect::Stay,
                    FormAction::OpenEditor {
                        field_index,
                        initial,
                    } => {
                        self.editor_target = Some(EditorTarget::RolePromptField(field_index));
                        self.dialog = Some(dialog);
                        return RolesSkillsEffect::OpenEditor {
                            initial,
                            suffix: "role-prompt.md",
                        };
                    }
                    FormAction::Submit => {
                        let res = self.save_role_from_fields(fields, *is_new);
                        match res {
                            Ok(saved_name) => {
                                let ret = *return_after_save;
                                if let Some(pos) = self.roles.iter().position(|r| r == &saved_name)
                                {
                                    self.selected_role = pos;
                                    self.spawn_role_idx = pos;
                                    self.sync_spawn_skills_for_current_role();
                                }
                                if ret {
                                    return RolesSkillsEffect::RoleCreatedReturn {
                                        role_name: saved_name,
                                    };
                                }
                                return RolesSkillsEffect::ConfigChanged;
                            }
                            Err(e) => {
                                *error = Some(e);
                                self.dialog = Some(dialog);
                                return RolesSkillsEffect::Stay;
                            }
                        }
                    }
                    FormAction::Stay | FormAction::TriggerNewRole => {
                        self.dialog = Some(dialog);
                        return RolesSkillsEffect::Stay;
                    }
                }
            }
            ActiveDialog::RoleSkillsChecklist {
                role_name,
                scope,
                items,
                selected,
                error,
            } => match key.code {
                KeyCode::Esc => return RolesSkillsEffect::Stay,
                KeyCode::Down | KeyCode::Char('j') => {
                    if *selected + 1 < items.len() {
                        *selected += 1;
                    }
                    self.dialog = Some(dialog);
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    *selected = selected.saturating_sub(1);
                    self.dialog = Some(dialog);
                }
                KeyCode::Char(' ') => {
                    if let Some(it) = items.get_mut(*selected) {
                        it.1 = !it.1;
                    }
                    self.dialog = Some(dialog);
                }
                KeyCode::Tab => {
                    *scope = if scope == "user" {
                        "project".into()
                    } else {
                        "user".into()
                    };
                    self.dialog = Some(dialog);
                }
                KeyCode::Enter => {
                    let chosen: Vec<String> = items
                        .iter()
                        .filter(|(_, on)| *on)
                        .map(|(n, _)| n.clone())
                        .collect();
                    let Some(mut spec) = self.config.roles.get(role_name).cloned() else {
                        return RolesSkillsEffect::Stay;
                    };
                    spec.skills = chosen;
                    let save_res = if scope == "project" {
                        upsert_project_roles(
                            &self.config_root,
                            &self.project_config_path(),
                            &[spec],
                        )
                    } else {
                        upsert_role_in_toml(&self.user_config_path(), &spec)
                    };
                    match save_res {
                        Ok(()) => {
                            let live = self.live_agents_using_role(role_name);
                            let _ = self.reload_from_disk();
                            self.notice = Self::next_start_notice(
                                &format!("role '{role_name}' skills"),
                                &live,
                            );
                            return RolesSkillsEffect::ConfigChanged;
                        }
                        Err(e) => {
                            *error = Some(e.to_string());
                            self.dialog = Some(dialog);
                        }
                    }
                }
                _ => self.dialog = Some(dialog),
            },
            ActiveDialog::NewSkillForm {
                fields,
                selected,
                error,
            } => {
                let mut temp = crate::patterns_studio::forms::StudioForm {
                    kind: crate::patterns_studio::forms::FormKind::Filter,
                    title: String::new(),
                    fields: fields.clone(),
                    selected: *selected,
                    error: error.clone(),
                    confirm_prompt: None,
                };
                let act = temp.handle_key(key);
                *fields = temp.fields;
                *selected = temp.selected;
                *error = None;
                match act {
                    FormAction::Cancel => return RolesSkillsEffect::Stay,
                    FormAction::Submit => {
                        let scope = fields[0].value.trim();
                        let name = fields[1].value.trim().to_owned();
                        let desc = fields[2].value.trim().to_owned();
                        let dir = if scope == "project" {
                            project_skills_dir(&self.cwd)
                        } else {
                            user_skills_dir(&self.config_root)
                        };
                        match create_skill_file(&dir, &name, &desc, None) {
                            Ok(path) => {
                                let _ = self.reload_from_disk();
                                if let Some(pos) = self.skills.iter().position(|d| d.name == name) {
                                    self.selected_skill = pos;
                                }
                                self.notice = format!(
                                    "Created skill '{name}' at {} (takes_effect: next_start)",
                                    path.display()
                                );
                                return RolesSkillsEffect::ConfigChanged;
                            }
                            Err(e) => {
                                *error = Some(e.to_string());
                                self.dialog = Some(dialog);
                            }
                        }
                    }
                    _ => self.dialog = Some(dialog),
                }
            }
            ActiveDialog::SkillAssignRoles {
                skill_name,
                items,
                selected,
                error,
            } => match key.code {
                KeyCode::Esc => return RolesSkillsEffect::Stay,
                KeyCode::Down | KeyCode::Char('j') => {
                    if *selected + 1 < items.len() {
                        *selected += 1;
                    }
                    self.dialog = Some(dialog);
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    *selected = selected.saturating_sub(1);
                    self.dialog = Some(dialog);
                }
                KeyCode::Char(' ') => {
                    if let Some(it) = items.get_mut(*selected) {
                        it.1 = !it.1;
                    }
                    self.dialog = Some(dialog);
                }
                KeyCode::Enter => {
                    let mut failed = None;
                    for (role_name, wanted) in items.iter() {
                        let currently = self
                            .config
                            .roles
                            .get(role_name)
                            .is_some_and(|r| r.skills.iter().any(|s| s == skill_name));
                        if *wanted != currently
                            && let Some(role_spec) = self.config.roles.get(role_name)
                            && let Err(e) = mutate_role_skill_in_toml(
                                &self.user_config_path(),
                                role_spec,
                                skill_name,
                                *wanted,
                            )
                        {
                            failed = Some(e.to_string());
                            break;
                        }
                    }
                    if let Some(e) = failed {
                        *error = Some(e);
                        self.dialog = Some(dialog);
                    } else {
                        let _ = self.reload_from_disk();
                        let live = self.live_agents_using_skill(skill_name);
                        self.notice = Self::next_start_notice(
                            &format!("skill '{skill_name}' role assignments"),
                            &live,
                        );
                        return RolesSkillsEffect::ConfigChanged;
                    }
                }
                _ => self.dialog = Some(dialog),
            },
            ActiveDialog::ConfirmDeleteRole { role_name } => match key.code {
                KeyCode::Enter | KeyCode::Char('y') | KeyCode::Char('Y') => {
                    let u =
                        delete_role_in_toml(&self.user_config_path(), role_name).unwrap_or(false);
                    let p = delete_role_in_toml(&self.project_config_path(), role_name)
                        .unwrap_or(false);
                    let _ = self.reload_from_disk();
                    self.notice = if u || p {
                        format!(
                            "Deleted custom override for role '{role_name}' (takes_effect: next_start)"
                        )
                    } else {
                        format!("Built-in role '{role_name}' has no custom override to delete")
                    };
                    return RolesSkillsEffect::ConfigChanged;
                }
                KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => {
                    return RolesSkillsEffect::Stay;
                }
                _ => self.dialog = Some(dialog),
            },
        }
        RolesSkillsEffect::Stay
    }

    fn save_role_from_fields(
        &mut self,
        fields: &[FormField],
        is_new: bool,
    ) -> Result<String, String> {
        let scope = fields[0].value.trim();
        let name = fields[1].value.trim().to_owned();
        validate_slug(&name)?;
        if is_new && self.config.roles.contains_key(&name) {
            return Err(format!("Role {name:?} already exists"));
        }
        let vendor = fields[2].value.trim().to_owned();
        if !self.config.vendors.contains_key(&vendor) {
            return Err(format!(
                "Unknown vendor {vendor:?} (projects cannot define custom vendors)"
            ));
        }
        let model = (!fields[3].value.trim().is_empty()).then(|| fields[3].value.trim().to_owned());
        let fallback: Vec<String> = fields[4]
            .value
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        let must_differ_from =
            (!fields[5].value.trim().is_empty()).then(|| fields[5].value.trim().to_owned());
        let worktree = fields[6].value == "true";
        let ceiling = PermissionCeiling::parse_str(fields[7].value.trim())
            .ok_or_else(|| "Invalid permission ceiling".to_owned())?;
        let read_only_default = fields[8].value == "true";
        let skills: Vec<String> = fields[9]
            .value
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        let prompt = fields[10].value.clone();

        let existing = self.config.roles.get(&name);
        let role = RoleSpec {
            name: name.clone(),
            vendor,
            model,
            fallback,
            must_differ_from,
            worktree,
            can_spawn: existing.is_some_and(|r| r.can_spawn),
            resource_role: existing
                .map(|r| r.resource_role)
                .unwrap_or(RoleResourceTier::Worker),
            permission_ceiling: ceiling,
            read_only_default,
            required_capabilities: existing
                .map(|r| r.required_capabilities.clone())
                .unwrap_or_default(),
            skills,
            prompt: (!prompt.trim().is_empty()).then_some(prompt),
            builtin: existing.is_some_and(|r| r.builtin),
        };

        if scope == "project" {
            // Enforces all project security rules: cannot define vendors, cannot widen permissions.
            upsert_project_roles(&self.config_root, &self.project_config_path(), &[role])
                .map_err(|e| e.to_string())?;
        } else {
            upsert_role_in_toml(&self.user_config_path(), &role).map_err(|e| e.to_string())?;
        }
        let live = self.live_agents_using_role(&name);
        self.reload_from_disk()?;
        self.notice = Self::next_start_notice(&format!("role '{name}'"), &live);
        Ok(name)
    }

    pub fn render(&self, frame: &mut Frame<'_>, area: Rect, ascii: bool) {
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
                " Roles & Skills [{}] | 1:Roles 2:Skills 3:Spawn | Esc:close ",
                self.tab.label()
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
            StudioTab::Roles => self.render_roles_tab(frame, vert[0], ascii, sel_style),
            StudioTab::Skills => self.render_skills_tab(frame, vert[0], ascii, sel_style),
            StudioTab::Spawn => self.render_spawn_tab(frame, vert[0], ascii, sel_style),
        }

        let keys = match self.tab {
            StudioTab::Roles => "j/k:move n:new e:edit c:skills-check s/Enter:spawn d:delete",
            StudioTab::Skills => {
                "j/k:move n:new e/Enter:$EDITOR g:global d:disable a:roles r:restore"
            }
            StudioTab::Spawn => "Tab:section h/l:role Space:toggle-skill Enter/Ctrl-s:spawn",
        };
        let note_line = if self.notice.is_empty() {
            Line::from("Ready (edits to roles/skills apply on next_start)")
        } else {
            Line::from(self.notice.as_str())
        };
        frame.render_widget(Paragraph::new(vec![note_line, Line::from(keys)]), vert[1]);

        if let Some(dialog) = &self.dialog {
            self.render_dialog(frame, area, dialog, ascii, sel_style);
        }
    }

    fn render_roles_tab(&self, frame: &mut Frame<'_>, area: Rect, ascii: bool, sel_style: Style) {
        let left_w = if area.width >= 100 { 30 } else { 22 };
        let panes = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Length(left_w), Constraint::Min(25)])
            .split(area);

        let role_total = self.roles.len() + 1;
        let left_block = Block::default()
            .borders(Borders::ALL)
            .border_set(box_border(ascii))
            .title(format!(" Roles ({}) ", self.roles.len()))
            .title_bottom(format!(
                " j/k  {}/{} ",
                (self.selected_role + 1).min(role_total),
                role_total
            ));
        let left_inner = left_block.inner(panes[0]);
        frame.render_widget(left_block, panes[0]);

        let vis_h = left_inner.height as usize;
        let offset = if self.selected_role >= vis_h && vis_h > 0 {
            self.selected_role + 1 - vis_h
        } else {
            0
        };
        self.last_list_area.set(left_inner);
        self.last_list_offset.set(offset);
        let mut rows: Vec<Line<'_>> = Vec::new();
        for idx in offset..(self.roles.len() + 1).min(offset + vis_h) {
            let is_sel = idx == self.selected_role;
            let mark = if is_sel { ">" } else { " " };
            let text = if let Some(name) = self.roles.get(idx) {
                format!("{mark} {name}")
            } else {
                let label = if ascii {
                    "+ nuevo rol..."
                } else {
                    NEW_ROLE_OPTION
                };
                format!("{mark} {label}")
            };
            rows.push(Line::from(Span::styled(
                text,
                if is_sel { sel_style } else { Style::default() },
            )));
        }
        frame.render_widget(Paragraph::new(rows), left_inner);

        let right_block = Block::default()
            .borders(Borders::ALL)
            .border_set(box_border(ascii))
            .title(" Role Detail & Usage ");
        let right_inner = right_block.inner(panes[1]);
        frame.render_widget(right_block, panes[1]);

        let mut lines = Vec::new();
        if let Some(name) = self.roles.get(self.selected_role)
            && let Some(role) = self.config.roles.get(name)
        {
            let installed = self
                .config
                .vendors
                .get(&role.vendor)
                .is_some_and(|v| v.available());
            let live = self.live_agents_using_role(name);
            let pats = self.patterns_using_role(name);
            lines.push(Line::from(format!("Role:       {}", role.name)));
            lines.push(Line::from(format!(
                "Vendor:     {} ({})",
                role.vendor,
                if installed {
                    "installed"
                } else {
                    "not on PATH"
                }
            )));
            lines.push(Line::from(format!(
                "Model:      {}",
                role.model.as_deref().unwrap_or("(default)")
            )));
            lines.push(Line::from(format!(
                "Fallback:   {}",
                if role.fallback.is_empty() {
                    "(none)".into()
                } else {
                    role.fallback.join(", ")
                }
            )));
            lines.push(Line::from(format!(
                "Must differ: {}",
                role.must_differ_from.as_deref().unwrap_or("(none)")
            )));
            lines.push(Line::from(format!(
                "Worktree:   {} | Ceiling: {} | RO: {}",
                role.worktree,
                role.permission_ceiling.as_str(),
                role.read_only_default
            )));
            lines.push(Line::from(format!(
                "Skills:     {}",
                if role.skills.is_empty() {
                    "(auto/global)".into()
                } else {
                    role.skills.join(", ")
                }
            )));
            lines.push(Line::from(format!(
                "Live agents: {}",
                if live.is_empty() {
                    "0".into()
                } else {
                    format!("{} ({})", live.len(), live.join(", "))
                }
            )));
            lines.push(Line::from(format!(
                "Patterns:   {}",
                if pats.is_empty() {
                    "0".into()
                } else {
                    format!("{} ({})", pats.len(), pats.join(", "))
                }
            )));
            lines.push(Line::from(format!(
                "Prompt:     {}",
                role.prompt
                    .as_deref()
                    .and_then(|p| p.lines().next())
                    .unwrap_or("")
            )));
        } else {
            lines.push(Line::from("Press Enter to create a new role."));
        }
        frame.render_widget(
            Paragraph::new(lines).wrap(Wrap { trim: false }),
            right_inner,
        );
    }

    fn render_skills_tab(&self, frame: &mut Frame<'_>, area: Rect, ascii: bool, sel_style: Style) {
        let left_w = if area.width >= 100 { 32 } else { 26 };
        let panes = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Length(left_w), Constraint::Min(25)])
            .split(area);

        let skill_total = self.skills.len();
        let mut left_block = Block::default()
            .borders(Borders::ALL)
            .border_set(box_border(ascii))
            .title(format!(" Skills ({skill_total}) "));
        if skill_total > 0 {
            left_block = left_block.title_bottom(format!(
                " j/k  {}/{} ",
                (self.selected_skill + 1).min(skill_total),
                skill_total
            ));
        }
        let left_inner = left_block.inner(panes[0]);
        frame.render_widget(left_block, panes[0]);

        let vis_h = left_inner.height as usize;
        let offset = if self.selected_skill >= vis_h && vis_h > 0 {
            self.selected_skill + 1 - vis_h
        } else {
            0
        };
        self.last_list_area.set(left_inner);
        self.last_list_offset.set(offset);
        let mut rows = Vec::new();
        for (i, doc) in self.skills.iter().enumerate().skip(offset).take(vis_h) {
            let is_sel = i == self.selected_skill;
            let mark = if is_sel { ">" } else { " " };
            let tag = match doc.tier {
                SkillTier::Project => "[P]",
                SkillTier::User => "[U]",
                SkillTier::Builtin => "[B]",
            };
            let flags = format!(
                "{}{}",
                if doc.is_global { "G" } else { "" },
                if doc.is_disabled { "!" } else { "" }
            );
            let suffix = if flags.is_empty() {
                String::new()
            } else {
                format!(" ({flags})")
            };
            let text = format!("{mark} {tag} {}{suffix}", doc.name);
            rows.push(Line::from(Span::styled(
                text,
                if is_sel { sel_style } else { Style::default() },
            )));
        }
        frame.render_widget(Paragraph::new(rows), left_inner);

        let right_block = Block::default()
            .borders(Borders::ALL)
            .border_set(box_border(ascii))
            .title(" Skill Precedence & Preview ");
        let right_inner = right_block.inner(panes[1]);
        frame.render_widget(right_block, panes[1]);

        let mut lines = Vec::new();
        if let Some(doc) = self.skills.get(self.selected_skill) {
            let shadowed = if doc.shadowed_tiers.is_empty() {
                "none".into()
            } else {
                doc.shadowed_tiers
                    .iter()
                    .map(|t| t.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let live = self.live_agents_using_skill(&doc.name);
            lines.push(Line::from(format!(
                "Winning tier: {} (shadows: {shadowed})",
                doc.tier.as_str()
            )));
            lines.push(Line::from(format!(
                "Global: {} | Disabled: {} | Path: {}",
                doc.is_global,
                doc.is_disabled,
                doc.path
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "built-in".into())
            )));
            lines.push(Line::from(format!(
                "Live agents: {}",
                if live.is_empty() {
                    "0".into()
                } else {
                    live.join(", ")
                }
            )));
            lines.push(Line::from("---"));
            for md_line in doc.to_markdown().lines().skip(self.scroll_y) {
                lines.push(Line::from(md_line.to_owned()));
            }
        }
        frame.render_widget(
            Paragraph::new(lines).wrap(Wrap { trim: false }),
            right_inner,
        );
    }

    fn render_spawn_tab(&self, frame: &mut Frame<'_>, area: Rect, ascii: bool, sel_style: Style) {
        self.last_list_area.set(Rect::default());
        self.last_list_offset.set(0);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_set(box_border(ascii))
            .title(" Spawn Agent with Per-Agent Skills ");
        let inner = block.inner(area);
        frame.render_widget(block, area);

        let role_label = self
            .roles
            .get(self.spawn_role_idx)
            .cloned()
            .unwrap_or_else(|| {
                if ascii {
                    "+ nuevo rol...".into()
                } else {
                    NEW_ROLE_OPTION.into()
                }
            });

        let mut lines = Vec::new();
        lines.push(Line::from(Span::styled(
            format!(
                "{} Role (h/l): < {role_label} >",
                if self.spawn_focus == 0 { ">" } else { " " }
            ),
            if self.spawn_focus == 0 {
                sel_style
            } else {
                Style::default()
            },
        )));
        lines.push(Line::from(format!(
            "{} Skills for this agent (Space toggles):",
            if self.spawn_focus == 1 { ">" } else { " " }
        )));
        let max_skills = (inner.height as usize).saturating_sub(5).max(1);
        let offset = if self.spawn_skill_cursor >= max_skills {
            self.spawn_skill_cursor + 1 - max_skills
        } else {
            0
        };
        for (i, (name, default_on, checked)) in self
            .spawn_skills
            .iter()
            .enumerate()
            .skip(offset)
            .take(max_skills)
        {
            let is_cur = self.spawn_focus == 1 && i == self.spawn_skill_cursor;
            let box_mark = if *checked { "[x]" } else { "[ ]" };
            let tag = if *default_on { " (role)" } else { "" };
            let row = format!(
                "  {} {box_mark} {name}{tag}",
                if is_cur { ">" } else { " " }
            );
            lines.push(Line::from(Span::styled(
                row,
                if is_cur { sel_style } else { Style::default() },
            )));
        }
        lines.push(Line::from(Span::styled(
            format!(
                "{} Task: {}",
                if self.spawn_focus == 2 { ">" } else { " " },
                self.spawn_task
            ),
            if self.spawn_focus == 2 {
                sel_style
            } else {
                Style::default()
            },
        )));
        frame.render_widget(Paragraph::new(lines), inner);
    }

    fn render_dialog(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        dialog: &ActiveDialog,
        ascii: bool,
        sel_style: Style,
    ) {
        let w = area.width.min(84);
        let h = area.height.min(20);
        let rect = Rect::new(
            area.x + (area.width.saturating_sub(w)) / 2,
            area.y + (area.height.saturating_sub(h)) / 2,
            w,
            h,
        );
        frame.render_widget(Clear, rect);
        let title = match dialog {
            ActiveDialog::RoleForm { is_new: true, .. } => " New Role ",
            ActiveDialog::RoleForm { is_new: false, .. } => " Edit Role ",
            ActiveDialog::RoleSkillsChecklist { role_name, .. } => {
                // Static title; role shown inside
                let _ = role_name;
                " Role Skills Checklist "
            }
            ActiveDialog::NewSkillForm { .. } => " New Skill (Template) ",
            ActiveDialog::SkillAssignRoles { .. } => " Assign Skill to Roles ",
            ActiveDialog::ConfirmDeleteRole { .. } => " Delete Role Override ",
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .border_set(box_border(ascii))
            .title(title);
        let inner = block.inner(rect);
        frame.render_widget(block, rect);

        let mut lines = Vec::new();
        match dialog {
            ActiveDialog::RoleForm {
                fields,
                selected,
                usage_summary,
                error,
                ..
            } => {
                lines.push(Line::from(format!("Impact: {usage_summary}")));
                for (i, f) in fields.iter().enumerate() {
                    let is_sel = i == *selected;
                    let mark = if is_sel { ">" } else { " " };
                    let val = if f.value.len() > 38 {
                        format!("{}...", &f.value[..35])
                    } else {
                        f.value.clone()
                    };
                    lines.push(Line::from(Span::styled(
                        format!("{mark} {:<12}: {val}", f.label),
                        if is_sel { sel_style } else { Style::default() },
                    )));
                }
                if let Some(f) = fields.get(*selected) {
                    lines.push(Line::from(format!("Hint: {}", f.hint)));
                }
                if let Some(e) = error {
                    lines.push(Line::from(format!("Error: {e}")));
                }
                lines.push(Line::from(
                    "Tab/Arrows:nav Ctrl-e:$EDITOR Enter:save Esc:cancel",
                ));
            }
            ActiveDialog::RoleSkillsChecklist {
                role_name,
                scope,
                items,
                selected,
                error,
            } => {
                lines.push(Line::from(format!(
                    "Role: {role_name} | Scope: {scope} (Tab switches user/project)"
                )));
                let vis = (inner.height as usize).saturating_sub(4).max(1);
                let off = if *selected >= vis {
                    *selected + 1 - vis
                } else {
                    0
                };
                for (i, (name, on)) in items.iter().enumerate().skip(off).take(vis) {
                    let is_sel = i == *selected;
                    let mark = if is_sel { ">" } else { " " };
                    let chk = if *on { "[x]" } else { "[ ]" };
                    lines.push(Line::from(Span::styled(
                        format!("{mark} {chk} {name}"),
                        if is_sel { sel_style } else { Style::default() },
                    )));
                }
                if let Some(e) = error {
                    lines.push(Line::from(format!("Error: {e}")));
                }
                lines.push(Line::from("Space:toggle Enter:save Esc:cancel"));
            }
            ActiveDialog::NewSkillForm {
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
                if let Some(e) = error {
                    lines.push(Line::from(format!("Error: {e}")));
                }
                lines.push(Line::from("Tab:next Enter:create Esc:cancel"));
            }
            ActiveDialog::SkillAssignRoles {
                skill_name,
                items,
                selected,
                error,
            } => {
                lines.push(Line::from(format!("Assign skill '{skill_name}' to roles:")));
                for (i, (rname, on)) in items.iter().enumerate() {
                    let is_sel = i == *selected;
                    let mark = if is_sel { ">" } else { " " };
                    let chk = if *on { "[x]" } else { "[ ]" };
                    lines.push(Line::from(Span::styled(
                        format!("{mark} {chk} {rname}"),
                        if is_sel { sel_style } else { Style::default() },
                    )));
                }
                if let Some(e) = error {
                    lines.push(Line::from(format!("Error: {e}")));
                }
                lines.push(Line::from("Space:toggle Enter:save Esc:cancel"));
            }
            ActiveDialog::ConfirmDeleteRole { role_name } => {
                lines.push(Line::from(format!(
                    "Delete custom role override '{role_name}'? [y/N]"
                )));
            }
        }
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
    }
}
