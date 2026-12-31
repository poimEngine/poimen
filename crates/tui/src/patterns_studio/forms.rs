//! Keyboard forms for editing agents, topics, creating/duplicating/saving patterns, and launching runs (#556).

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use poimen_config::patterns::PatternScope;
use std::path::{Path, PathBuf};

/// Sentinel value offered in every role selector for #557 (`+ nuevo rol…`).
pub const NEW_ROLE_OPTION: &str = "+ nuevo rol…";

#[derive(Clone, Debug)]
pub enum FieldKind {
    Text,
    Choice(Vec<String>),
    Suggestions(Vec<String>),
    Bool,
    /// Multi-line text field with `$EDITOR` trigger (`Ctrl-e` or `E` when not typing).
    LongText,
}

#[derive(Clone, Debug)]
pub struct FormField {
    pub label: String,
    pub value: String,
    pub kind: FieldKind,
    pub hint: String,
}

impl FormField {
    pub fn text(
        label: impl Into<String>,
        value: impl Into<String>,
        hint: impl Into<String>,
    ) -> Self {
        Self {
            label: label.into(),
            value: value.into(),
            kind: FieldKind::Text,
            hint: hint.into(),
        }
    }

    pub fn long_text(
        label: impl Into<String>,
        value: impl Into<String>,
        hint: impl Into<String>,
    ) -> Self {
        Self {
            label: label.into(),
            value: value.into(),
            kind: FieldKind::LongText,
            hint: hint.into(),
        }
    }

    pub fn choice(
        label: impl Into<String>,
        value: impl Into<String>,
        options: Vec<String>,
        hint: impl Into<String>,
    ) -> Self {
        Self {
            label: label.into(),
            value: value.into(),
            kind: FieldKind::Choice(options),
            hint: hint.into(),
        }
    }

    pub fn boolean(label: impl Into<String>, value: bool, hint: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            value: if value { "true" } else { "false" }.into(),
            kind: FieldKind::Bool,
            hint: hint.into(),
        }
    }

    pub fn cycle(&mut self, delta: isize) {
        match &self.kind {
            FieldKind::Choice(opts) | FieldKind::Suggestions(opts) if !opts.is_empty() => {
                let pos = opts.iter().position(|o| o == &self.value).unwrap_or(0);
                let next = (pos as isize + delta).rem_euclid(opts.len() as isize) as usize;
                self.value = opts[next].clone();
            }
            FieldKind::Bool => {
                self.value = if self.value == "true" {
                    "false".into()
                } else {
                    "true".into()
                };
            }
            _ => {}
        }
    }

    pub fn is_text(&self) -> bool {
        matches!(
            self.kind,
            FieldKind::Text | FieldKind::LongText | FieldKind::Suggestions(_)
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FormKind {
    Prompt,
    Rename,
    Restore,
    Wire { from: usize, to: usize },
    EditAgent { index: Option<usize> },
    EditTopic { index: Option<usize> },
    NewPattern,
    DuplicatePattern,
    SavePattern,
    DeletePattern,
    RunPattern,
    Filter,
}

#[derive(Clone, Debug)]
pub struct StudioForm {
    pub kind: FormKind,
    pub title: String,
    pub fields: Vec<FormField>,
    pub selected: usize,
    pub error: Option<String>,
    pub confirm_prompt: Option<String>,
}

pub enum FormAction {
    Stay,
    Cancel,
    Submit,
    OpenEditor { field_index: usize, initial: String },
    TriggerNewRole,
}

impl StudioForm {
    pub fn confirm(kind: FormKind, title: impl Into<String>, prompt: impl Into<String>) -> Self {
        Self {
            kind,
            title: title.into(),
            fields: Vec::new(),
            selected: 0,
            error: None,
            confirm_prompt: Some(prompt.into()),
        }
    }

    pub fn fields(kind: FormKind, title: impl Into<String>, fields: Vec<FormField>) -> Self {
        Self {
            kind,
            title: title.into(),
            fields,
            selected: 0,
            error: None,
            confirm_prompt: None,
        }
    }

    pub fn val(&self, idx: usize) -> &str {
        self.fields.get(idx).map(|f| f.value.as_str()).unwrap_or("")
    }

    /// Compute live exact destination path preview for New / Duplicate / Save forms.
    pub fn target_path_preview(&self, config_root: &Path, cwd: &Path) -> Option<PathBuf> {
        let (scope_idx, name_idx) = match self.kind {
            FormKind::NewPattern => (1, 2),
            FormKind::DuplicatePattern | FormKind::SavePattern => (0, 1),
            _ => return None,
        };
        let scope = if self.val(scope_idx) == "user" {
            PatternScope::User
        } else {
            PatternScope::Project
        };
        let name = self.val(name_idx).trim();
        let display_name = if name.is_empty() { "<name>" } else { name };
        Some(
            scope
                .dir(config_root, cwd)
                .join(format!("{display_name}.toml")),
        )
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> FormAction {
        self.error = None;
        if self.confirm_prompt.is_some() {
            return match key.code {
                KeyCode::Enter | KeyCode::Char('y') | KeyCode::Char('Y') => FormAction::Submit,
                KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Char('q') => {
                    FormAction::Cancel
                }
                _ => FormAction::Stay,
            };
        }

        if self.fields.is_empty() {
            return match key.code {
                KeyCode::Esc => FormAction::Cancel,
                KeyCode::Enter => FormAction::Submit,
                _ => FormAction::Stay,
            };
        }

        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl
            && key.code == KeyCode::Char('u')
            && let Some(f) = self.fields.get_mut(self.selected)
            && matches!(f.kind, FieldKind::Suggestions(_))
        {
            f.value.clear();
            return FormAction::Stay;
        }
        if ctrl
            && matches!(key.code, KeyCode::Char('e') | KeyCode::Char('E'))
            && let Some(f) = self.fields.get(self.selected)
            && matches!(f.kind, FieldKind::LongText)
        {
            return FormAction::OpenEditor {
                field_index: self.selected,
                initial: f.value.clone(),
            };
        }
        if ctrl && matches!(key.code, KeyCode::Char('s') | KeyCode::Char('S')) {
            return FormAction::Submit;
        }

        match key.code {
            KeyCode::Esc => FormAction::Cancel,
            KeyCode::Tab | KeyCode::Down => {
                self.selected = (self.selected + 1) % self.fields.len();
                FormAction::Stay
            }
            KeyCode::BackTab | KeyCode::Up => {
                self.selected = if self.selected == 0 {
                    self.fields.len() - 1
                } else {
                    self.selected - 1
                };
                FormAction::Stay
            }
            KeyCode::Left => {
                if let Some(f) = self.fields.get_mut(self.selected) {
                    f.cycle(-1);
                }
                FormAction::Stay
            }
            KeyCode::Right => {
                if let Some(f) = self.fields.get_mut(self.selected) {
                    f.cycle(1);
                }
                FormAction::Stay
            }
            KeyCode::Char(' ') => {
                if let Some(f) = self.fields.get_mut(self.selected) {
                    if !f.is_text() {
                        f.cycle(1);
                    } else {
                        f.value.push(' ');
                    }
                }
                FormAction::Stay
            }
            KeyCode::Enter => {
                if let Some(f) = self.fields.get(self.selected)
                    && matches!(f.kind, FieldKind::Choice(_))
                    && f.value == NEW_ROLE_OPTION
                {
                    return FormAction::TriggerNewRole;
                }
                FormAction::Submit
            }
            KeyCode::Backspace => {
                if let Some(f) = self.fields.get_mut(self.selected)
                    && f.is_text()
                {
                    f.value.pop();
                }
                FormAction::Stay
            }
            KeyCode::Char(c) if !ctrl => {
                if let Some(f) = self.fields.get_mut(self.selected) {
                    if !f.is_text() {
                        if c == 'j' {
                            self.selected = (self.selected + 1) % self.fields.len();
                        } else if c == 'k' {
                            self.selected = if self.selected == 0 {
                                self.fields.len() - 1
                            } else {
                                self.selected - 1
                            };
                        } else if c == 'h' {
                            f.cycle(-1);
                        } else if c == 'l' {
                            f.cycle(1);
                        }
                    } else {
                        f.value.push(c);
                    }
                }
                FormAction::Stay
            }
            _ => FormAction::Stay,
        }
    }
}
