//! Interactive `:config` / `:themes` studio (`07`, `07.7`, `07.9`, `07.31`, `10 §2.4`, `14 §7`, `#649`).
//!
//! Provides live switching and atomic persistence of Theme Presets (Poimen Dark/Light Aquamarine,
//! Catppuccin Mocha, TC-07 4.5:1 Catppuccin Latte, ANSI 16), Color Depth, Keymap Profiles
//! (Default vs Vim/K9s/Ranger), Layout Presets, and Effective Config diagnostics with winning file
//! sources and validation errors.

use crate::theme::resolve;
use crossterm::event::{Event, KeyCode, KeyEventKind, MouseButton, MouseEventKind};
use poimen_config::{
    BorderStyle, Config, KeymapProfile, LayoutPreset, Resolved, Source, ThemePreset, UserPrefEdit,
};
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::symbols::border;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigSection {
    Appearance,
    Keybindings,
    Layout,
    Diagnostics,
}

impl ConfigSection {
    pub const ALL: &'static [Self] = &[
        Self::Appearance,
        Self::Keybindings,
        Self::Layout,
        Self::Diagnostics,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Appearance => "1 Appearance & Themes",
            Self::Keybindings => "2 Keybindings",
            Self::Layout => "3 Layout & TUI",
            Self::Diagnostics => "4 Effective Config",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::Appearance => "1:Themes",
            Self::Keybindings => "2:Keys",
            Self::Layout => "3:Layout",
            Self::Diagnostics => "4:Effective",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Appearance => Self::Keybindings,
            Self::Keybindings => Self::Layout,
            Self::Layout => Self::Diagnostics,
            Self::Diagnostics => Self::Appearance,
        }
    }

    pub fn prev(self) -> Self {
        match self {
            Self::Appearance => Self::Diagnostics,
            Self::Keybindings => Self::Appearance,
            Self::Layout => Self::Keybindings,
            Self::Diagnostics => Self::Layout,
        }
    }
}

/// Effect returned by `ConfigStudio::input` to the TUI backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigEffect {
    None,
    Close,
    Reload,
    ApplyAndSave {
        edits: Vec<UserPrefEdit>,
        layout_preset: Option<LayoutPreset>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConfigHit {
    Section(ConfigSection),
    Row(usize),
    Reload,
    Close,
}

/// Interactive state for `:config` / `:themes`.
pub struct ConfigStudio {
    pub section: ConfigSection,
    pub selected: usize,
    pub scroll: usize,
    pub status: Option<String>,
    pub last_error: Option<String>,
    diagnostics: Vec<(String, String, String)>,
    hits: Vec<(Rect, ConfigHit)>,
}

impl ConfigStudio {
    pub fn open(
        initial_section: ConfigSection,
        resolved: Option<&Resolved>,
        fallback_config: &Config,
        last_error: Option<String>,
    ) -> Self {
        let diagnostics = build_diagnostics(resolved, fallback_config);
        Self {
            section: initial_section,
            selected: 0,
            scroll: 0,
            status: None,
            last_error,
            diagnostics,
            hits: Vec::new(),
        }
    }

    pub fn refresh_diagnostics(
        &mut self,
        resolved: Option<&Resolved>,
        fallback_config: &Config,
        last_error: Option<String>,
    ) {
        self.diagnostics = build_diagnostics(resolved, fallback_config);
        self.last_error = last_error;
    }

    fn row_count(&self) -> usize {
        match self.section {
            ConfigSection::Appearance => ThemePreset::ALL.len() + 3,
            ConfigSection::Keybindings => KeymapProfile::ALL.len(),
            ConfigSection::Layout => LayoutPreset::ALL.len() + 3,
            ConfigSection::Diagnostics => self.diagnostics.len().max(1),
        }
    }

    pub fn input(&mut self, event: &Event, cfg: &Config, mouse: bool) -> ConfigEffect {
        match event {
            Event::Key(k) if k.kind != KeyEventKind::Release => match k.code {
                KeyCode::Esc | KeyCode::Char('q') => ConfigEffect::Close,
                KeyCode::Tab => {
                    self.section = self.section.next();
                    self.selected = 0;
                    self.scroll = 0;
                    ConfigEffect::None
                }
                KeyCode::BackTab => {
                    self.section = self.section.prev();
                    self.selected = 0;
                    self.scroll = 0;
                    ConfigEffect::None
                }
                KeyCode::Char('1') => self.switch_section(ConfigSection::Appearance),
                KeyCode::Char('2') => self.switch_section(ConfigSection::Keybindings),
                KeyCode::Char('3') => self.switch_section(ConfigSection::Layout),
                KeyCode::Char('4') => self.switch_section(ConfigSection::Diagnostics),
                KeyCode::Down | KeyCode::Char('j') => {
                    if self.section == ConfigSection::Diagnostics {
                        self.scroll = self.scroll.saturating_add(1);
                    } else {
                        let max = self.row_count().saturating_sub(1);
                        self.selected = (self.selected + 1).min(max);
                    }
                    ConfigEffect::None
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    if self.section == ConfigSection::Diagnostics {
                        self.scroll = self.scroll.saturating_sub(1);
                    } else {
                        self.selected = self.selected.saturating_sub(1);
                    }
                    ConfigEffect::None
                }
                KeyCode::PageDown => {
                    self.scroll = self.scroll.saturating_add(8);
                    ConfigEffect::None
                }
                KeyCode::PageUp => {
                    self.scroll = self.scroll.saturating_sub(8);
                    ConfigEffect::None
                }
                KeyCode::Char('r') => ConfigEffect::Reload,
                KeyCode::Enter | KeyCode::Char(' ') => self.activate_row(self.selected, cfg),
                _ => ConfigEffect::None,
            },
            Event::Mouse(m) if mouse => match m.kind {
                MouseEventKind::ScrollDown => {
                    if self.section == ConfigSection::Diagnostics {
                        self.scroll = self.scroll.saturating_add(3);
                    } else {
                        let max = self.row_count().saturating_sub(1);
                        self.selected = (self.selected + 1).min(max);
                    }
                    ConfigEffect::None
                }
                MouseEventKind::ScrollUp => {
                    if self.section == ConfigSection::Diagnostics {
                        self.scroll = self.scroll.saturating_sub(3);
                    } else {
                        self.selected = self.selected.saturating_sub(1);
                    }
                    ConfigEffect::None
                }
                MouseEventKind::Down(MouseButton::Left) => {
                    let hit = self.hits.iter().rev().find_map(|&(r, h)| {
                        (m.column >= r.x
                            && m.column < r.x.saturating_add(r.width)
                            && m.row >= r.y
                            && m.row < r.y.saturating_add(r.height))
                        .then_some(h)
                    });
                    match hit {
                        Some(ConfigHit::Section(sec)) => self.switch_section(sec),
                        Some(ConfigHit::Row(idx)) => {
                            self.selected = idx;
                            self.activate_row(idx, cfg)
                        }
                        Some(ConfigHit::Reload) => ConfigEffect::Reload,
                        Some(ConfigHit::Close) => ConfigEffect::Close,
                        None => ConfigEffect::None,
                    }
                }
                _ => ConfigEffect::None,
            },
            _ => ConfigEffect::None,
        }
    }

    fn switch_section(&mut self, sec: ConfigSection) -> ConfigEffect {
        self.section = sec;
        self.selected = 0;
        self.scroll = 0;
        ConfigEffect::None
    }

    fn activate_row(&mut self, idx: usize, cfg: &Config) -> ConfigEffect {
        match self.section {
            ConfigSection::Appearance => {
                if let Some(&preset) = ThemePreset::ALL.get(idx) {
                    return ConfigEffect::ApplyAndSave {
                        edits: vec![UserPrefEdit::ThemePreset(preset)],
                        layout_preset: None,
                    };
                }
                let extra = idx - ThemePreset::ALL.len();
                match extra {
                    0 => ConfigEffect::ApplyAndSave {
                        edits: vec![UserPrefEdit::ColorDepth(cfg.theme.color_depth.next())],
                        layout_preset: None,
                    },
                    1 => {
                        let next = match cfg.tui.border_style {
                            BorderStyle::Rounded => BorderStyle::Plain,
                            BorderStyle::Plain => BorderStyle::Ascii,
                            BorderStyle::Ascii => BorderStyle::Rounded,
                        };
                        ConfigEffect::ApplyAndSave {
                            edits: vec![UserPrefEdit::BorderStyle(next)],
                            layout_preset: None,
                        }
                    }
                    2 => ConfigEffect::ApplyAndSave {
                        edits: vec![UserPrefEdit::AsciiOnly(!cfg.tui.ascii_only)],
                        layout_preset: None,
                    },
                    _ => ConfigEffect::None,
                }
            }
            ConfigSection::Keybindings => {
                if let Some(&profile) = KeymapProfile::ALL.get(idx) {
                    ConfigEffect::ApplyAndSave {
                        edits: vec![UserPrefEdit::KeymapProfile(profile)],
                        layout_preset: None,
                    }
                } else {
                    ConfigEffect::None
                }
            }
            ConfigSection::Layout => {
                if let Some(&preset) = LayoutPreset::ALL.get(idx) {
                    return ConfigEffect::ApplyAndSave {
                        edits: vec![UserPrefEdit::LayoutPreset(preset)],
                        layout_preset: Some(preset),
                    };
                }
                let extra = idx - LayoutPreset::ALL.len();
                match extra {
                    0 => {
                        let next = match cfg.tui.show_tab_bar {
                            None => Some(true),
                            Some(true) => Some(false),
                            Some(false) => None,
                        };
                        ConfigEffect::ApplyAndSave {
                            edits: vec![UserPrefEdit::ShowTabBar(next)],
                            layout_preset: None,
                        }
                    }
                    1 => ConfigEffect::ApplyAndSave {
                        edits: vec![UserPrefEdit::ShowFooter(!cfg.tui.show_footer)],
                        layout_preset: None,
                    },
                    2 => ConfigEffect::ApplyAndSave {
                        edits: vec![UserPrefEdit::Mouse(!cfg.tui.mouse)],
                        layout_preset: None,
                    },
                    _ => ConfigEffect::None,
                }
            }
            ConfigSection::Diagnostics => ConfigEffect::Reload,
        }
    }

    pub fn render(&mut self, frame: &mut Frame<'_>, area: Rect, cfg: &Config, ascii: bool) {
        self.hits.clear();
        let pal = resolve(&cfg.theme, ascii);
        let bset = if ascii {
            border::Set {
                top_left: "+",
                top_right: "+",
                bottom_left: "+",
                bottom_right: "+",
                vertical_left: "|",
                vertical_right: "|",
                horizontal_top: "-",
                horizontal_bottom: "-",
            }
        } else {
            border::ROUNDED
        };
        let accent = if ascii {
            Style::default().add_modifier(Modifier::BOLD)
        } else {
            Style::default()
                .fg(pal.border_focus)
                .add_modifier(Modifier::BOLD)
        };
        let highlight = if ascii {
            Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED)
        } else {
            Style::default()
                .bg(pal.selection_bg)
                .fg(pal.selection_fg)
                .add_modifier(Modifier::BOLD)
        };

        frame.render_widget(Clear, area);
        let close_lbl = if ascii { "[x]" } else { "[×]" };
        let block = Block::default()
            .borders(Borders::ALL)
            .border_set(bset)
            .border_style(accent)
            .title(" Configurations & Themes (:config) ")
            .title_top(Line::from(Span::styled(close_lbl, accent)).right_aligned());
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let close_w = close_lbl.chars().count() as u16;
        if area.width > close_w + 1 {
            self.hits.push((
                Rect::new(area.x + area.width - 1 - close_w, area.y, close_w, 1),
                ConfigHit::Close,
            ));
        }
        if inner.height < 6 || inner.width < 30 {
            return;
        }

        let wide = inner.width >= 88;
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(if wide { 0 } else { 1 }),
                Constraint::Min(4),
                Constraint::Length(1),
            ])
            .split(inner);

        let body_rect = if wide {
            let cols = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([Constraint::Length(25), Constraint::Min(30)])
                .split(rows[1]);
            self.render_rail(frame, cols[0], accent, highlight);
            cols[1]
        } else {
            self.render_tab_strip(frame, rows[0], accent, highlight);
            rows[1]
        };

        match self.section {
            ConfigSection::Appearance => {
                self.render_appearance(frame, body_rect, cfg, &pal, accent, highlight, ascii)
            }
            ConfigSection::Keybindings => {
                self.render_keybindings(frame, body_rect, cfg, &pal, accent, highlight, ascii)
            }
            ConfigSection::Layout => {
                self.render_layout(frame, body_rect, cfg, accent, highlight, ascii)
            }
            ConfigSection::Diagnostics => {
                self.render_diagnostics(frame, body_rect, &pal, accent, ascii)
            }
        }

        self.render_footer(frame, rows[2], accent);
    }

    fn render_rail(&mut self, frame: &mut Frame<'_>, area: Rect, accent: Style, highlight: Style) {
        let mut lines = Vec::new();
        for (idx, &sec) in ConfigSection::ALL.iter().enumerate() {
            let active = sec == self.section;
            let prefix = if active { "> " } else { "  " };
            let st = if active { highlight } else { Style::default() };
            let rect = Rect::new(area.x, area.y + idx as u16, area.width.saturating_sub(1), 1);
            if idx < usize::from(area.height) {
                self.hits.push((rect, ConfigHit::Section(sec)));
            }
            lines.push(Line::from(Span::styled(
                format!("{prefix}{:<21}", sec.label()),
                st,
            )));
        }
        let mut panel = Vec::with_capacity(lines.len() + 2);
        panel.extend(lines);
        panel.push(Line::default());
        panel.push(Line::from(Span::styled("  Tab / 1-4 switch", accent)));
        frame.render_widget(Paragraph::new(panel), area);
    }

    fn render_tab_strip(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        accent: Style,
        highlight: Style,
    ) {
        let mut spans = Vec::new();
        let mut x = area.x;
        for &sec in ConfigSection::ALL {
            let lbl = format!(" {} ", sec.short_label());
            let w = lbl.chars().count() as u16;
            if x.saturating_add(w) > area.right() {
                break;
            }
            let st = if sec == self.section {
                highlight
            } else {
                accent
            };
            self.hits
                .push((Rect::new(x, area.y, w, 1), ConfigHit::Section(sec)));
            spans.push(Span::styled(lbl, st));
            spans.push(Span::raw(" "));
            x = x.saturating_add(w + 1);
        }
        frame.render_widget(Paragraph::new(Line::from(spans)), area);
    }

    #[allow(clippy::too_many_arguments)]
    fn render_appearance(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        cfg: &Config,
        pal: &crate::theme::SemanticPalette,
        accent: Style,
        highlight: Style,
        ascii: bool,
    ) {
        let sec = if ascii { "s." } else { "§" };
        let mut lines = Vec::new();
        lines.push(Line::from(Span::styled(
            format!(" Theme Presets (00 {sec}3 Aquamarine + Catppuccin 4.5:1)"),
            accent,
        )));
        for (idx, &preset) in ThemePreset::ALL.iter().enumerate() {
            let active = cfg.theme.preset == preset;
            let sel = self.selected == idx;
            let mark = if active { "[*]" } else { "[ ]" };
            let ptr = if sel { ">" } else { " " };
            let st = if sel { highlight } else { Style::default() };
            let y = area.y + 1 + idx as u16;
            if y < area.bottom() {
                self.hits
                    .push((Rect::new(area.x, y, area.width, 1), ConfigHit::Row(idx)));
            }
            lines.push(Line::from(Span::styled(
                format!(
                    " {ptr} {mark} {:<26} ({})",
                    preset.display_name(),
                    preset.as_str()
                ),
                st,
            )));
        }

        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            " Terminal Rendering (07.31)",
            accent,
        )));
        let base_idx = ThemePreset::ALL.len();
        let toggles = [
            format!("Color depth:   {}", cfg.theme.color_depth.display_name()),
            format!("Border style:  {}", cfg.tui.border_style.as_str()),
            format!(
                "ASCII mode:    {}",
                if cfg.tui.ascii_only || ascii {
                    "on"
                } else {
                    "off"
                }
            ),
        ];
        for (offset, label) in toggles.into_iter().enumerate() {
            let idx = base_idx + offset;
            let sel = self.selected == idx;
            let ptr = if sel { ">" } else { " " };
            let st = if sel { highlight } else { Style::default() };
            let y = area.y + lines.len() as u16;
            if y < area.bottom() {
                self.hits
                    .push((Rect::new(area.x, y, area.width, 1), ConfigHit::Row(idx)));
            }
            lines.push(Line::from(Span::styled(format!(" {ptr} {label}"), st)));
        }

        // Live semantic swatch preview (`00 §3`)
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            format!(" Live Token Swatches (00 {sec}3)"),
            accent,
        )));
        let dot = if ascii { "*" } else { "●" };
        let fg = |col: Color| {
            if ascii {
                Style::default()
            } else {
                Style::default().fg(col).add_modifier(Modifier::BOLD)
            }
        };
        lines.push(Line::from(vec![
            Span::raw("   Focus "),
            Span::styled(format!("{dot} Aquamarine  "), fg(pal.border_focus)),
            Span::styled(format!("{dot} Working  "), fg(pal.status_working)),
            Span::styled(format!("{dot} Waiting  "), fg(pal.status_waiting)),
            Span::styled(format!("{dot} Done  "), fg(pal.status_done)),
            Span::styled(format!("{dot} Error"), fg(pal.status_error)),
        ]));
        lines.push(Line::from(vec![
            Span::raw("   Syntax "),
            Span::styled("fn ", fg(pal.syntax_keyword)),
            Span::styled("run", fg(pal.syntax_function)),
            Span::styled("(n: ", fg(pal.syntax_fg)),
            Span::styled("u32", fg(pal.syntax_type)),
            Span::styled(") -> ", fg(pal.syntax_operator)),
            Span::styled("\"ok\" ", fg(pal.syntax_string)),
            Span::styled("42", fg(pal.syntax_number)),
        ]));
        lines.push(Line::from(vec![
            Span::raw("   Primer "),
            Span::styled(format!("{dot} PR Open  "), fg(pal.pr_open)),
            Span::styled(format!("{dot} Merged  "), fg(pal.pr_merged)),
            Span::styled(format!("{dot} Closed  "), fg(pal.pr_closed)),
            Span::styled(format!("{dot} Draft"), fg(pal.pr_draft)),
        ]));

        frame.render_widget(Paragraph::new(lines), area);
    }

    #[allow(clippy::too_many_arguments)]
    fn render_keybindings(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        cfg: &Config,
        pal: &crate::theme::SemanticPalette,
        accent: Style,
        highlight: Style,
        ascii: bool,
    ) {
        let sec = if ascii { "s." } else { "§" };
        let mut lines = Vec::new();
        lines.push(Line::from(Span::styled(
            format!(" Shortcut Profiles (10 {sec}2.4 & 07.9)"),
            accent,
        )));
        for (idx, &profile) in KeymapProfile::ALL.iter().enumerate() {
            let active = cfg.keymap.profile == profile;
            let sel = self.selected == idx;
            let mark = if active { "[*]" } else { "[ ]" };
            let ptr = if sel { ">" } else { " " };
            let st = if sel { highlight } else { Style::default() };
            let y = area.y + 1 + idx as u16;
            if y < area.bottom() {
                self.hits
                    .push((Rect::new(area.x, y, area.width, 1), ConfigHit::Row(idx)));
            }
            lines.push(Line::from(Span::styled(
                format!(" {ptr} {mark} {}", profile.display_name()),
                st,
            )));
        }

        let collisions = crate::shortcuts::audit_collisions(crate::shortcuts::REGISTRY);
        let audit_style = if ascii {
            Style::default().add_modifier(Modifier::BOLD)
        } else if collisions.is_empty() {
            Style::default()
                .fg(pal.status_done)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
                .fg(pal.status_error)
                .add_modifier(Modifier::BOLD)
        };
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            format!(
                " Contract 10 {sec}4 Audit: {} bindings, {} collisions (Ctrl+P reserved for 06.2 Files)",
                crate::shortcuts::REGISTRY.len(),
                collisions.len()
            ),
            audit_style,
        )));
        lines.push(Line::from(format!(
            " Prefix: {} | Palette: Ctrl+Shift+P / Ctrl+K | PTY Escape: Ctrl+\\",
            cfg.keymap.prefix
        )));
        lines.push(Line::default());
        for entry in crate::shortcuts::REGISTRY.iter().take(10) {
            lines.push(Line::from(format!(
                "   {:<16} {:<24} {}",
                entry.binding,
                entry.scope.label(),
                entry.tooltip
            )));
        }

        frame.render_widget(Paragraph::new(lines), area);
    }

    fn render_layout(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        cfg: &Config,
        accent: Style,
        highlight: Style,
        ascii: bool,
    ) {
        let sec = if ascii { "s." } else { "§" };
        let mut lines = Vec::new();
        lines.push(Line::from(Span::styled(
            format!(" Workspace Layout Presets (14 {sec}7)"),
            accent,
        )));
        for (idx, &preset) in LayoutPreset::ALL.iter().enumerate() {
            let active = cfg.tui.layout_preset == preset;
            let sel = self.selected == idx;
            let mark = if active { "[*]" } else { "[ ]" };
            let ptr = if sel { ">" } else { " " };
            let st = if sel { highlight } else { Style::default() };
            let y = area.y + 1 + idx as u16;
            if y < area.bottom() {
                self.hits
                    .push((Rect::new(area.x, y, area.width, 1), ConfigHit::Row(idx)));
            }
            lines.push(Line::from(Span::styled(
                format!(" {ptr} {mark} {}", preset.display_name()),
                st,
            )));
        }

        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            format!(" Chrome & Interaction (07.31 & 14 {sec}2)"),
            accent,
        )));
        let base_idx = LayoutPreset::ALL.len();
        let tab_label = match cfg.tui.show_tab_bar {
            None => "auto (hidden < 120 cols)",
            Some(true) => "always shown",
            Some(false) => "always hidden",
        };
        let toggles = [
            format!("Tab bar strip:  {tab_label}"),
            format!(
                "Global footer:  {}",
                if cfg.tui.show_footer {
                    "shown"
                } else {
                    "hidden"
                }
            ),
            format!(
                "Mouse support:  {}",
                if cfg.tui.mouse { "enabled" } else { "disabled" }
            ),
        ];
        for (offset, label) in toggles.into_iter().enumerate() {
            let idx = base_idx + offset;
            let sel = self.selected == idx;
            let ptr = if sel { ">" } else { " " };
            let st = if sel { highlight } else { Style::default() };
            let y = area.y + lines.len() as u16;
            if y < area.bottom() {
                self.hits
                    .push((Rect::new(area.x, y, area.width, 1), ConfigHit::Row(idx)));
            }
            lines.push(Line::from(Span::styled(format!(" {ptr} {label}"), st)));
        }

        frame.render_widget(Paragraph::new(lines), area);
    }

    fn render_diagnostics(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        pal: &crate::theme::SemanticPalette,
        accent: Style,
        ascii: bool,
    ) {
        let mut lines = Vec::new();
        lines.push(Line::from(Span::styled(
            " Effective Configuration & Winning Sources (j/k scroll)",
            accent,
        )));
        if let Some(err) = self.last_error.as_deref() {
            let err_style = if ascii {
                Style::default().add_modifier(Modifier::BOLD)
            } else {
                Style::default()
                    .fg(pal.status_error)
                    .add_modifier(Modifier::BOLD)
            };
            lines.push(Line::from(Span::styled(
                format!(" Validation error: {err}"),
                err_style,
            )));
        } else {
            let ok_style = if ascii {
                Style::default()
            } else {
                Style::default().fg(pal.status_done)
            };
            lines.push(Line::from(Span::styled(
                " Validation: OK (no configuration errors)",
                ok_style,
            )));
        }
        let body_h = usize::from(area.height).saturating_sub(lines.len());
        let max_scroll = self.diagnostics.len().saturating_sub(body_h);
        let skip = self.scroll.min(max_scroll);
        for (key, val, src) in self.diagnostics.iter().skip(skip).take(body_h) {
            lines.push(Line::from(format!("  {key:<24} {val:<22} [{src}]")));
        }
        frame.render_widget(Paragraph::new(lines), area);
    }

    fn render_footer(&mut self, frame: &mut Frame<'_>, area: Rect, accent: Style) {
        let left = self
            .status
            .as_deref()
            .unwrap_or(" Enter/Click apply & auto-save | Tab section | r reload | Esc close");
        frame.render_widget(Paragraph::new(left).style(accent), area);
        let reload_lbl = "[r Reload]";
        let close_lbl = "[Esc Done]";
        let rw = reload_lbl.len() as u16;
        let cw = close_lbl.len() as u16;
        if area.width >= rw + cw + 3 {
            let close_rect = Rect::new(area.right() - cw, area.y, cw, 1);
            let reload_rect = Rect::new(close_rect.x - rw - 1, area.y, rw, 1);
            frame.render_widget(Paragraph::new(reload_lbl).style(accent), reload_rect);
            frame.render_widget(Paragraph::new(close_lbl).style(accent), close_rect);
            self.hits.push((reload_rect, ConfigHit::Reload));
            self.hits.push((close_rect, ConfigHit::Close));
        }
    }
}

fn fmt_source(src: Option<&Source>) -> String {
    match src {
        Some(Source::Default) | None => "default".into(),
        Some(Source::User(f)) => format!("user:{f}"),
        Some(Source::Project(f)) => format!("project:{f}"),
    }
}

fn build_diagnostics(
    resolved: Option<&Resolved>,
    fallback: &Config,
) -> Vec<(String, String, String)> {
    let cfg = resolved.map(|r| &r.config).unwrap_or(fallback);
    let src = |k: &str| fmt_source(resolved.and_then(|r| r.sources.get(k)));
    let tab_val = match cfg.tui.show_tab_bar {
        None => "auto".into(),
        Some(true) => "true".into(),
        Some(false) => "false".into(),
    };
    vec![
        (
            "theme.preset".into(),
            cfg.theme.preset.as_str().into(),
            src("theme"),
        ),
        (
            "theme.color_depth".into(),
            cfg.theme.color_depth.as_str().into(),
            src("theme"),
        ),
        (
            "keymap.profile".into(),
            cfg.keymap.profile.as_str().into(),
            src("keymap"),
        ),
        (
            "keymap.prefix".into(),
            cfg.keymap.prefix.clone(),
            src("keymap"),
        ),
        (
            "tui.layout_preset".into(),
            cfg.tui.layout_preset.as_str().into(),
            src("tui"),
        ),
        (
            "tui.border_style".into(),
            cfg.tui.border_style.as_str().into(),
            src("tui"),
        ),
        ("tui.show_tab_bar".into(), tab_val, src("tui")),
        (
            "tui.show_footer".into(),
            cfg.tui.show_footer.to_string(),
            src("tui"),
        ),
        (
            "tui.ascii_only".into(),
            cfg.tui.ascii_only.to_string(),
            src("tui"),
        ),
        ("tui.mouse".into(), cfg.tui.mouse.to_string(), src("tui")),
        (
            "session.max_concurrent".into(),
            cfg.session.max_concurrent.to_string(),
            src("session.max_concurrent"),
        ),
        (
            "terminal.scrollback".into(),
            cfg.terminal.scrollback_lines.to_string(),
            src("terminal.scrollback_lines"),
        ),
        (
            "threads.quota_mib".into(),
            cfg.threads.quota_mib.to_string(),
            src("threads.quota_mib"),
        ),
        (
            "mesh.enabled".into(),
            cfg.mesh.enabled.to_string(),
            src("mesh"),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    #[test]
    fn config_studio_switches_themes_profiles_and_renders_cleanly_at_80x24_ascii() {
        let cfg = Config::default();
        let mut studio = ConfigStudio::open(ConfigSection::Appearance, None, &cfg, None);

        // Select Catppuccin Latte (index 3) and activate.
        for _ in 0..3 {
            studio.input(&Event::Key(KeyCode::Down.into()), &cfg, true);
        }
        let eff = studio.input(&Event::Key(KeyCode::Enter.into()), &cfg, true);
        assert_eq!(
            eff,
            ConfigEffect::ApplyAndSave {
                edits: vec![UserPrefEdit::ThemePreset(ThemePreset::CatppuccinLatte)],
                layout_preset: None,
            }
        );

        // Switch to Keybindings (2), select Vim/K9s, and activate.
        studio.input(&Event::Key(KeyCode::Char('2').into()), &cfg, true);
        studio.input(&Event::Key(KeyCode::Down.into()), &cfg, true);
        let eff = studio.input(&Event::Key(KeyCode::Enter.into()), &cfg, true);
        assert_eq!(
            eff,
            ConfigEffect::ApplyAndSave {
                edits: vec![UserPrefEdit::KeymapProfile(KeymapProfile::VimK9s)],
                layout_preset: None,
            }
        );

        // Verify 80x24 pure ASCII rendering across all 4 sections.
        for &sec in ConfigSection::ALL {
            studio.section = sec;
            let backend = TestBackend::new(80, 24);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal
                .draw(|f| studio.render(f, f.area(), &cfg, true))
                .unwrap();
            let buf = terminal.backend().buffer();
            let mut out = String::new();
            for y in 0..24 {
                for x in 0..80 {
                    out.push_str(buf[(x, y)].symbol());
                }
                out.push('\n');
            }
            assert!(out.is_ascii(), "section {sec:?} leaked non-ASCII:\n{out}");
        }
    }
}
