//! A searchable list of existing palette commands. Only fixed entries can be submitted.
use super::*;
use crate::focus::Action;
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind};

struct Entry {
    group: &'static str,
    label: &'static str,
    command: &'static str,
    aliases: &'static str,
    hint: &'static str,
}

const fn entry(
    group: &'static str,
    label: &'static str,
    command: &'static str,
    aliases: &'static str,
    hint: &'static str,
) -> Entry {
    Entry {
        group,
        label,
        command,
        aliases,
        hint,
    }
}

#[rustfmt::skip]
const ENTRIES: &[Entry] = &[
    entry("Workspace", "New workspace", "ws new", "crear abrir nuevo espacio trabajo", "Start a shell in a separate workspace."),
    entry("Workspace", "Rename workspace", "ws rename", "renombrar cambiar nombre espacio trabajo", "Edit the name of the active workspace."),
    entry("Workspace", "Close workspace...", "ws close", "cerrar espacio trabajo", "Review all tabs and running sessions before closing."),
    entry("Threads", "Chat with an agent", "chat", "agente conversacion mensajes threads attach files permissions turns", "Open a thread. F1 shows actions, Tab switches Terminal / Chat."),
    entry("Tabs", "New tab", "tab new", "nueva crear abrir pestanas terminal", "Start a shell in the current workspace."),
    entry("Tabs", "Rename tab", "tab rename", "renombrar cambiar nombre pestanas", "Edit the name of the active tab."),
    entry("Tabs", "Close tab...", "tab close", "cerrar pestanas", "Review the sessions in this tab before closing."),
    entry("Panes", "Split side by side", "vsplit", "vertical dividir panel lado derecha", "Open a new shell next to this pane."),
    entry("Panes", "Split top and bottom", "split", "horizontal dividir panel abajo", "Open a new shell below this pane."),
    entry("Panes", "Focus next pane", "pane next", "siguiente panel cambiar foco", "Move keyboard input to the next pane in this tab."),
    entry("Panes", "Toggle zoom", "zoom", "ampliar restaurar panel", "Expand this pane or restore the split layout."),
    entry("Panes", "Search terminal history", "find", "search output scrollback", "Search this pane's output. Use / to enter a query."),
    entry("Connect", "Open SSH terminal", "ssh", "abrir conectar servidor remoto", "Connect to a host, an SSH alias or a Poimen peer."),
    entry("Connect", "Manage network", "network", "mesh gestionar red emparejar permisos", "Pair machines, review access and change network settings."),
    entry("Connect", "Remote machines", "hosts", "wireguard equipos maquinas remotas", "Open Poimen on a configured WireGuard machine."),
    entry("Agents", "Browse roles", "roles", "agentes lanzar rol", "Choose a role to start an agent."),
    entry("Agents", "Manage skills", "skills", "agentes habilidades", "Review skills and toggle global availability."),
    entry("Agents", "Browse patterns", "patterns", "agentes patrones", "Inspect a team pattern before starting it."),
    entry("Agents", "Compare agents (fan-out)", "fanout", "agentes fanout compare comparar race paralelo multiagente", "Run one task on several agents in separate worktrees and compare results."),
    entry("Agents", "Attention inbox", "attention", "inbox bandeja atencion next blocked waiting approvals", "Review approvals, questions, errors and finished agents across all workspaces."),
    entry("Agents", "Browse backlog", "backlog", "pending tasks todo", "Review pending work."),
    entry("Agents", "Inspect runs", "runs", "executions results", "Check execution status and results."),
    entry("Agents", "Browse events", "events", "topics activity", "Inspect events by topic."),
    entry("Agents", "Follow workflows", "work", "agentes flujos ejecuciones", "Inspect runs, review results and answer questions."),
    entry("Accounts", "Accounts and usage", "accounts", "cuentas uso limites cuota claude codex antigravity gemini perfiles historial", "Manage provider accounts and inspect quota percentages, resets and history."),
    entry("Tools", "Git changes", "diff", "cambios archivos commit", "Review files, stage changes and create commits."),
    entry("Tools", "Tasks and memory", "tasks", "tareas memoria procesos ram", "Inspect running sessions and their memory usage."),
    entry("Tools", "Manage plugins", "plugins", "complementos extensiones", "Review, enable or reload local plugins."),
    entry("Resize", "Widen pane", "resize >", "increase width", "Give this pane more columns."),
    entry("Resize", "Narrow pane", "resize <", "decrease width", "Give this pane fewer columns."),
    entry("Resize", "Make pane taller", "resize +", "increase height", "Give this pane more rows."),
    entry("Resize", "Make pane shorter", "resize -", "decrease height", "Give this pane fewer rows."),
    entry("Resize", "Equalize panes", "resize =", "balance reset proportions", "Reset the split proportions."),
    entry("View", "Toggle sidebar", "sidebar", "explorador barra lateral ocultar mostrar", "Show or hide the workspace explorer."),
    entry("View", "Session summary", "summary", "info inspect detalles contexto agentes sesion resumen", "Inspect environment, repository, context window, connectors, agents and files (Ctrl+I)."),
    entry("View", "Reload configuration", "reload", "recargar configuracion ajustes", "Apply changes to your local configuration."),
    entry("View", "Keyboard shortcuts", "help", "ayuda teclado atajos", "View navigation keys and command examples."),
    entry("View", "Detach from Poimen", "detach", "salir desconectar", "Leave this interface and keep your sessions running."),
];

pub(crate) fn normalize(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .map(|c| match c {
            'á' => 'a',
            'é' => 'e',
            'í' => 'i',
            'ó' => 'o',
            'ú' | 'ü' => 'u',
            'ñ' => 'n',
            _ => c,
        })
        .collect()
}

pub struct Menu {
    query: String,
    matches: Vec<&'static Entry>,
    selected: usize,
}

impl Default for Menu {
    fn default() -> Self {
        Self {
            query: String::new(),
            matches: ENTRIES.iter().collect(),
            selected: 0,
        }
    }
}

impl Menu {
    fn filter(&mut self) {
        self.selected = 0;
        let query = normalize(self.query.trim().trim_start_matches(':'));
        self.matches = ENTRIES
            .iter()
            .filter(|e| {
                let text =
                    format!("{} {} {} {}", e.group, e.label, e.command, e.aliases).to_lowercase();
                query.split_whitespace().all(|word| text.contains(word))
            })
            .collect();
        // Prefer an exact command, e.g. "work" over "workspace" or "split" over "vsplit".
        if let Some(i) = self
            .matches
            .iter()
            .position(|e| e.command == query)
            .or_else(|| {
                self.matches
                    .iter()
                    .position(|e| e.aliases.split_whitespace().any(|a| a == query))
            })
        {
            self.matches[..=i].rotate_right(1);
        }
    }

    fn choose(&self, index: usize) -> Option<Action> {
        self.matches
            .get(index)
            .map(|e| Action::SubmitCommand(e.command.into()))
    }

    /// None keeps the menu open. Action::None dismisses it without running a command.
    pub fn input(&mut self, event: &Event, layout: &LayoutMetrics, mouse: bool) -> Option<Action> {
        use KeyCode::*;
        let key = match event {
            Event::Key(k) if k.kind != KeyEventKind::Release => *k,
            Event::Paste(text) => {
                self.query.extend(
                    text.chars()
                        .filter(|c| !c.is_control())
                        .take(64usize.saturating_sub(self.query.chars().count())),
                );
                self.filter();
                return None;
            }
            Event::Mouse(m) if mouse => match m.kind {
                MouseEventKind::ScrollDown => Down.into(),
                MouseEventKind::ScrollUp => Up.into(),
                MouseEventKind::Down(MouseButton::Left) => match layout.hit_test(m.column, m.row) {
                    Some(HitAction::ActionRow(i)) => return self.choose(i),
                    Some(HitAction::CloseOverlay) => Esc.into(),
                    Some(HitAction::ClearActions) => {
                        *self = Self::default();
                        return None;
                    }
                    _ => return None,
                },
                _ => return None,
            },
            _ => return None,
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let last = self.matches.len().saturating_sub(1);
        match key.code {
            Esc => return Some(Action::None),
            Char('c') if ctrl => return Some(Action::None),
            Enter if key.kind == KeyEventKind::Press => return self.choose(self.selected),
            Up | BackTab => self.selected = self.selected.checked_sub(1).unwrap_or(last),
            Down | Tab => {
                self.selected = if self.selected >= last {
                    0
                } else {
                    self.selected + 1
                }
            }
            Home => self.selected = 0,
            End => self.selected = last,
            Char('u') if ctrl => *self = Self::default(),
            Backspace => {
                self.query.pop();
                self.filter();
            }
            Char(c)
                if !ctrl
                    && !key.modifiers.contains(KeyModifiers::ALT)
                    && !c.is_control()
                    && self.query.chars().count() < 64 =>
            {
                self.query.push(c);
                self.filter();
            }
            _ => {}
        }
        None
    }

    pub fn render(&self, frame: &mut Frame<'_>, state: &ViewState, metrics: &mut LayoutMetrics) {
        let area = frame.area();
        frame
            .buffer_mut()
            .set_style(area, Style::default().add_modifier(Modifier::DIM));
        metrics.regions.clear();
        metrics.sidebar_rect = None;
        metrics.agents_rect = None;
        let w = area.width.min(80);
        let h = area.height.saturating_sub(4).clamp(8, 21).min(area.height);
        let rect = Rect::new(
            area.x + (area.width - w) / 2,
            area.y + (area.height - h).div_ceil(2),
            w,
            h,
        );
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let palette = resolve_palette(&state.theme);
        let (accent, highlight) = if state.effective_ascii() {
            (bold, bold.add_modifier(Modifier::REVERSED))
        } else {
            (
                bold.fg(palette.accent_nav),
                bold.fg(palette.selection_fg).bg(palette.selection_bg),
            )
        };
        let count = self.matches.len();
        let pos = (self.selected + 1).min(count);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_set(active_border_set(state))
            .border_style(accent)
            .title(" Actions ")
            .title_top(Line::from(format!(" {pos}/{count} ")).right_aligned());
        let inner = block.inner(rect);
        frame.render_widget(Clear, rect);
        frame.render_widget(block, rect);
        if inner.height < 6 || inner.width < 12 {
            return;
        }
        let line = |y| Rect::new(inner.x, y, inner.width, 1);
        let row = line(inner.y);
        let width = row
            .width
            .saturating_sub(if row.width >= 24 { 12 } else { 4 });
        let field = Rect::new(row.x + 3, row.y, width, 1);
        frame.render_widget(Paragraph::new(" / ").style(accent), row);
        let len = Span::raw(&self.query).width() as u16;
        let scroll = len.saturating_sub(width - 1);
        let search = if self.query.is_empty() {
            "Search actions...   Try chat, backlog or help"
        } else {
            self.query.as_str()
        };
        frame.render_widget(
            Paragraph::new(search).scroll((0, scroll)).style(bold),
            field,
        );
        frame.set_cursor_position(Position::new(field.x + len - scroll, field.y));
        if !self.query.is_empty() && inner.width >= 24 {
            let rect = Rect::new(inner.right() - 8, inner.y, 7, 1);
            frame.render_widget(Paragraph::new("[Clear]").style(accent), rect);
            metrics.regions.push(HitRegion {
                rect,
                action: HitAction::ClearActions,
            });
        }
        let start = inner.y + 2;
        let rows = inner.height - 5;
        if count == 0 {
            frame.render_widget(
                Paragraph::new(" No results. Try ssh, tab or close."),
                line(start),
            );
        }
        for (i, offset, e) in visible_rows(&self.matches, self.selected, rows) {
            let selected = i == self.selected;
            let style = if selected {
                highlight
            } else {
                Style::default()
            };
            let marker = if selected { " > " } else { "   " };
            let rect = line(start + offset);
            let mut spans = vec![Span::raw(marker)];
            if inner.width >= 50 {
                spans.push(Span::styled(
                    format!(
                        "{:<12}",
                        if offset == 0 || self.matches[i - 1].group != e.group {
                            e.group
                        } else {
                            ""
                        }
                    ),
                    if selected { style } else { accent },
                ));
            }
            spans.push(Span::raw(e.label));
            let left = Line::from(spans);
            let room = usize::from(inner.width).saturating_sub(left.width());
            frame.render_widget(Paragraph::new(left).style(style), rect);
            if e.command.len() + 3 <= room {
                let cmd = format!(":{} ", e.command);
                frame.render_widget(
                    Paragraph::new(cmd).right_aligned().style(style),
                    Rect::new(rect.right() - room as u16, rect.y, room as u16, 1),
                );
            }
            metrics.regions.push(HitRegion {
                rect,
                action: HitAction::ActionRow(i),
            });
        }
        if let Some(e) = self.matches.get(self.selected) {
            let target = match e.command {
                "ws rename" | "ws close" => state.active_workspace.map(|id| id.to_string()),
                "tab rename" | "tab close" => state.active_tab.map(|id| id.to_string()),
                _ => None,
            };
            let hint = match target {
                Some(id) => format!(" [{id}] {}", e.hint),
                None => format!(" {}", e.hint),
            };
            frame.render_widget(Paragraph::new(hint).style(bold), line(inner.bottom() - 2));
        }
        let footer = if inner.width >= 56 {
            " Up/Down select   Ctrl-u clear"
        } else {
            ""
        };
        frame.render_widget(
            Paragraph::new(footer).style(accent),
            line(inner.bottom() - 1),
        );
        if count > 0 && inner.width >= 26 {
            let rect = Rect::new(inner.right() - 25, inner.bottom() - 1, 12, 1);
            frame.render_widget(Paragraph::new("[Enter Open]").style(highlight), rect);
            metrics.regions.push(HitRegion {
                rect,
                action: HitAction::ActionRow(self.selected),
            });
        }
        let rect = Rect::new(inner.right() - 11, inner.bottom() - 1, 10, 1);
        frame.render_widget(Paragraph::new("[Esc Back]").style(accent), rect);
        metrics.regions.push(HitRegion {
            rect,
            action: HitAction::CloseOverlay,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{PaletteCommand, parse_command};

    #[test]
    fn every_entry_uses_a_real_command_and_closing_always_requires_review() {
        for e in ENTRIES {
            let cmd = parse_command(e.command).unwrap();
            assert!(!matches!(
                cmd,
                PaletteCommand::StopSession | PaletteCommand::OpenActions
            ));
        }
        let layout = LayoutMetrics::default();
        for (query, expected) in [
            ("cerrar PESTAÑA", PaletteCommand::CloseTab),
            ("workspace cerrar", PaletteCommand::CloseWorkspace),
            ("nombre pestanas", PaletteCommand::RenameTab),
            ("abrir ssh", PaletteCommand::OpenSsh(None)),
            ("red", PaletteCommand::OpenNetwork),
            ("split", PaletteCommand::SplitHorizontal),
            (":work", PaletteCommand::Work(Vec::new())),
            ("siguiente panel", PaletteCommand::NextPane),
            ("pending tasks", PaletteCommand::OpenBacklogOverlay),
            ("executions", PaletteCommand::OpenRunsOverlay),
            ("events", PaletteCommand::OpenEventsOverlay),
            ("attention", PaletteCommand::JumpNextAttention),
            ("fanout", PaletteCommand::OpenFanout),
            ("comparar", PaletteCommand::OpenFanout),
            ("race", PaletteCommand::OpenFanout),
            ("search history", PaletteCommand::Find(None)),
            ("equalize panes", PaletteCommand::Resize(None)),
            ("configuración", PaletteCommand::ReloadConfig),
        ] {
            let mut menu = Menu::default();
            assert_eq!(
                menu.input(&Event::Paste(format!("{query}\r\n")), &layout, true),
                None
            );
            let Some(Action::SubmitCommand(command)) =
                menu.input(&Event::Key(KeyCode::Enter.into()), &layout, true)
            else {
                panic!("no command for {query}");
            };
            assert_eq!(parse_command(&command).unwrap(), expected, "{query}");
        }
    }

    #[test]
    fn typing_or_pasting_an_unknown_command_cannot_execute_it() {
        let layout = LayoutMetrics::default();
        let mut menu = Menu::default();
        assert_eq!(
            menu.input(&Event::Paste(":stop\n".into()), &layout, false),
            None
        );
        let mut press = |key| menu.input(&Event::Key(key), &layout, false);
        assert_eq!(press(KeyCode::Enter.into()), None);
        assert_eq!(
            press(crossterm::event::KeyEvent::new(
                KeyCode::Char('u'),
                KeyModifiers::CONTROL
            )),
            None
        );
        for c in "sshx".chars() {
            assert_eq!(press(KeyCode::Char(c).into()), None);
        }
        assert_eq!(press(KeyCode::Enter.into()), None);
        assert_eq!(press(KeyCode::Backspace.into()), None);
        assert_eq!(
            press(KeyCode::Enter.into()),
            Some(Action::SubmitCommand("ssh".into()))
        );
        assert_eq!(press(KeyCode::Esc.into()), Some(Action::None));
    }
}
