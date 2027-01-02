//! Universal Fuzzy Command & Entity Palette (`Ctrl+Shift+P`, `Ctrl+K`, `F1`, `Ctrl-b Space`, `:actions`).
//!
//! Combines static validated commands with live workspace entities (threads `:chat`, agents/panes,
//! workspaces/worktrees, attention items, linked PRs/issues, and patterns) using accent-insensitive
//! ES/EN fuzzy matching (`#648`, Contract `00 §7.6` & `10 §3.1`).
use super::*;
use crate::focus::Action;
use crate::workspace_tree::canonical_provider_name;
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind};
use poimen_protocol::v2::Uuid;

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
    entry("View", "Configurations and themes", "config", "settings preferencias apariencia keybindings layout diagnostico", "Configure themes (Catppuccin / Aquamarine), shortcut profiles, layouts, and effective config (Ctrl+,)."),
    entry("View", "Switch theme", "themes", "tema temas colores catppuccin mocha latte aquamarine dark light ansi", "Switch theme preset and color depth live with auto-save."),
    entry("View", "Reload configuration", "reload", "recargar configuracion ajustes", "Apply changes to your local configuration."),
    entry("View", "Keyboard shortcuts", "help", "ayuda teclado atajos", "View navigation keys and command examples."),
    entry("View", "Detach from Poimen", "detach", "salir desconectar", "Leave this interface and keep your sessions running."),
];

/// Action executed when selecting an item from the Universal Palette.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PaletteTarget {
    Command(String),
    FocusAgent(SessionId),
    FocusThread(Uuid),
    SelectWorkspace(WorkspaceId),
}

#[derive(Debug, Clone)]
struct PaletteItem {
    group: String,
    label: String,
    /// Right-aligned badge (`:command` for static actions, live status/counts for entities).
    badge: String,
    /// Canonical command string for exact-command prioritization (static entries only).
    command: Option<String>,
    aliases: String,
    hint: String,
    target: PaletteTarget,
}

impl PaletteItem {
    fn from_static(e: &Entry) -> Self {
        Self {
            group: e.group.to_string(),
            label: e.label.to_string(),
            badge: format!(":{}", e.command),
            command: Some(e.command.to_string()),
            aliases: e.aliases.to_string(),
            hint: e.hint.to_string(),
            target: PaletteTarget::Command(e.command.to_string()),
        }
    }

    fn to_action(&self) -> Action {
        match &self.target {
            PaletteTarget::Command(cmd) => Action::SubmitCommand(cmd.clone()),
            PaletteTarget::FocusAgent(sid) => Action::FocusAgent(*sid),
            PaletteTarget::FocusThread(tid) => Action::FocusThread(*tid),
            PaletteTarget::SelectWorkspace(ws) => Action::SelectWorkspace(*ws),
        }
    }
}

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

/// Score a normalized single query token against a single normalized candidate field.
/// Returns `None` if characters of `token` do not appear in order within `haystack`.
fn score_field(token: &str, haystack: &str, allow_fuzzy: bool) -> Option<u32> {
    if token.is_empty() {
        return Some(1);
    }
    if haystack == token {
        return Some(400);
    }
    if haystack.starts_with(token) {
        return Some(320);
    }
    if let Some(pos) = haystack.find(token) {
        let boundary = pos == 0
            || haystack[..pos]
                .chars()
                .next_back()
                .is_some_and(|c| !c.is_alphanumeric());
        return Some(if boundary { 260 } else { 200 });
    }
    if !allow_fuzzy {
        return None;
    }
    // Fuzzy subsequence matching within the field, rewarding consecutive runs & word boundaries.
    let needle: Vec<char> = token.chars().collect();
    let hay: Vec<char> = haystack.chars().collect();
    let mut ni = 0usize;
    let mut score = 0u32;
    let mut prev_match: Option<usize> = None;
    let mut first_match: Option<usize> = None;
    for (hi, &ch) in hay.iter().enumerate() {
        if ch == needle[ni] {
            let boundary = hi == 0 || !hay[hi - 1].is_alphanumeric();
            if first_match.is_none() {
                first_match = Some(hi);
            }
            if prev_match.is_some_and(|p| p + 1 == hi) {
                score += 24;
            } else if boundary {
                score += 20;
            } else {
                score += 8;
            }
            prev_match = Some(hi);
            ni += 1;
            if ni == needle.len() {
                let span = hi + 1 - first_match.unwrap_or(0);
                if span <= needle.len() * 3 + 2 {
                    return Some(score.min(180));
                }
                return None;
            }
        }
    }
    None
}

/// Score a full normalized query against one `PaletteItem`. Every whitespace-separated word must match.
/// Queries prefixed with `:` (`command_mode == true`) disable fuzzy subsequence matching so an
/// unknown explicit command like `:stop` can never accidentally match `:split`.
fn fuzzy_match_item(query: &str, item: &PaletteItem, command_mode: bool) -> Option<u32> {
    if query.is_empty() {
        return Some(1);
    }
    let norm_group = normalize(&item.group);
    let norm_label = normalize(&item.label);
    let norm_cmd = item.command.as_deref().map(normalize);
    let norm_aliases = normalize(&item.aliases);
    let alias_words: Vec<&str> = norm_aliases.split_whitespace().collect();
    let allow_fuzzy = !command_mode;

    let mut total = 0u32;
    for word in query.split_whitespace() {
        let mut best: Option<u32> = None;
        let mut consider = |candidate: Option<u32>| {
            if let Some(s) = candidate {
                best = Some(best.map_or(s, |cur| cur.max(s)));
            }
        };
        if let Some(cmd) = norm_cmd.as_deref() {
            consider(score_field(word, cmd, allow_fuzzy).map(|s| s + 140));
        }
        if !command_mode {
            consider(score_field(word, &norm_label, allow_fuzzy).map(|s| s + 100));
            consider(score_field(word, &norm_group, false));
        }
        for aw in &alias_words {
            consider(score_field(word, aw, allow_fuzzy));
        }
        total += best?;
    }

    // Prefer an exact command/label or label-prefix match over incidental alias matches.
    if norm_cmd.as_deref() == Some(query) {
        total += 1000;
    } else if norm_label == query {
        total += 900;
    } else if norm_cmd.is_none() && norm_label.starts_with(query) {
        total += 850;
    } else if alias_words.contains(&query) {
        total += 800;
    }
    Some(total)
}

pub struct Menu {
    query: String,
    items: Vec<PaletteItem>,
    matches: Vec<usize>,
    selected: usize,
    has_dynamic: bool,
}

impl Default for Menu {
    fn default() -> Self {
        let items: Vec<PaletteItem> = ENTRIES.iter().map(PaletteItem::from_static).collect();
        let matches = (0..items.len()).collect();
        Self {
            query: String::new(),
            items,
            matches,
            selected: 0,
            has_dynamic: false,
        }
    }
}

impl Menu {
    /// Build the Universal Fuzzy Palette populated with static actions AND live workspace entities
    /// (threads `:chat`, agents/panes, workspaces/worktrees, attention, PRs/issues, patterns).
    pub fn from_state(state: &ViewState) -> Self {
        let mut items: Vec<PaletteItem> = ENTRIES.iter().map(PaletteItem::from_static).collect();
        let static_len = items.len();
        let ascii = state.effective_ascii();

        // 1. Live `:chat` threads (`04`)
        for t in &state.sidebar.chat_threads {
            let prov = t
                .provider
                .as_deref()
                .map(canonical_provider_name)
                .unwrap_or_default();
            let ws_tag = t
                .workspace
                .map(|w| w.to_string())
                .unwrap_or_else(|| "chat".into());
            let label = if prov.is_empty() {
                t.title.clone()
            } else {
                format!("{} ({prov})", t.title)
            };
            let badge = format!("{} {}", t.activity.label(), t.activity.icon(ascii));
            items.push(PaletteItem {
                group: "Threads".into(),
                label,
                badge,
                command: None,
                aliases: format!(
                    "chat thread hilo conversacion {prov} {ws_tag} {}",
                    t.activity.label()
                ),
                hint: format!("Jump to :chat thread in {ws_tag}."),
                target: PaletteTarget::FocusThread(t.thread),
            });
        }

        // 2. Live Agents / Terminal Panes
        for s in &state.sessions {
            let eff = state.sidebar.effective_activity(s.id, s.activity);
            let name = s
                .agent_name
                .as_deref()
                .or(s.names.pane.as_deref())
                .or(s.pane_id.as_deref())
                .map(str::to_owned)
                .unwrap_or_else(|| s.id.to_string());
            let prov = s
                .agent_provider
                .as_deref()
                .map(canonical_provider_name)
                .unwrap_or_default();
            let ws_label = s
                .names
                .workspace
                .clone()
                .or_else(|| s.workspace.map(|w| w.to_string()))
                .unwrap_or_default();
            let mut label = name.clone();
            if !prov.is_empty() {
                label.push_str(&format!(" ({prov})"));
            }
            if !ws_label.is_empty() {
                label.push_str(&format!(" [{ws_label}]"));
            }
            let badge = format!("{} {}", eff.label(), eff.icon(ascii));
            let role = s.agent_role.as_deref().unwrap_or("");
            let pane = s.pane_id.as_deref().unwrap_or("");
            let tab = s.names.tab.as_deref().unwrap_or("");
            items.push(PaletteItem {
                group: "Agents".into(),
                label,
                badge,
                command: None,
                aliases: format!(
                    "agent agente pane terminal {} {role} {prov} {ws_label} {pane} {tab} {}",
                    s.id,
                    eff.label()
                ),
                hint: format!("Focus pane {} ({}).", s.id, eff.label()),
                target: PaletteTarget::FocusAgent(s.id),
            });
        }

        // 3. Workspaces (from directory & active sessions)
        let mut seen_ws = BTreeSet::new();
        for s in &state.sessions {
            if let Some(ws) = s.workspace
                && seen_ws.insert(ws)
            {
                let label = match s.names.workspace.as_deref() {
                    Some(n) => format!("{n} ({ws})"),
                    None => ws.to_string(),
                };
                items.push(PaletteItem {
                    group: "Workspaces".into(),
                    label,
                    badge: ws.to_string(),
                    command: None,
                    aliases: format!(
                        "workspace espacio proyecto {ws} {}",
                        s.names.workspace.as_deref().unwrap_or("")
                    ),
                    hint: format!("Switch active workspace to {ws}."),
                    target: PaletteTarget::SelectWorkspace(ws),
                });
            }
        }
        for (node, ws_name) in &state.directory {
            if node.tab.is_none() && seen_ws.insert(node.workspace) {
                let ws_id = node.workspace;
                let label = match ws_name.as_deref() {
                    Some(n) => format!("{n} ({ws_id})"),
                    None => ws_id.to_string(),
                };
                items.push(PaletteItem {
                    group: "Workspaces".into(),
                    label,
                    badge: ws_id.to_string(),
                    command: None,
                    aliases: format!(
                        "workspace espacio proyecto {ws_id} {}",
                        ws_name.as_deref().unwrap_or("")
                    ),
                    hint: format!("Switch active workspace to {ws_id}."),
                    target: PaletteTarget::SelectWorkspace(ws_id),
                });
            }
        }

        // 4. Git Worktrees / Changed repositories (`00` Rule 12: plain-text branch names)
        for grp in &state.change_groups {
            items.push(PaletteItem {
                group: "Worktrees".into(),
                label: format!("{} ({})", grp.repo_name, grp.branch),
                badge: format!("{} files", grp.items.len()),
                command: None,
                aliases: format!(
                    "worktree branch rama git diff cambios {} {}",
                    grp.repo_name, grp.branch
                ),
                hint: format!(
                    "Open Git Changes for {} ({}).",
                    grp.repo_name,
                    grp.worktree_path.display()
                ),
                target: PaletteTarget::Command("diff".into()),
            });
        }

        // 5. Pending Attention Items
        for attn in state.attention.visible_items() {
            let target = match &attn.target {
                crate::attention::AttentionTarget::PtySession(sid) => {
                    PaletteTarget::FocusAgent(*sid)
                }
                crate::attention::AttentionTarget::ChatThread { thread, .. } => {
                    PaletteTarget::FocusThread(*thread)
                }
                crate::attention::AttentionTarget::WorkWorkspace { .. }
                | crate::attention::AttentionTarget::NetworkJoin { .. } => {
                    PaletteTarget::Command("attention".into())
                }
            };
            items.push(PaletteItem {
                group: "Attention".into(),
                label: format!("{} - {}", attn.source, attn.summary),
                badge: format!("{} {}", attn.status.label(), attn.status.icon(ascii)),
                command: None,
                aliases: format!(
                    "attention atencion inbox pending {} {} {}",
                    attn.source, attn.context, attn.summary
                ),
                hint: "Jump directly to this attention item.".into(),
                target,
            });
        }

        // 6. Linked PRs / Issues (`05 §3.2`)
        for work in &state.summary.linked_work {
            items.push(PaletteItem {
                group: "Work".into(),
                label: work.clone(),
                badge: "linked".into(),
                command: None,
                aliases: format!("pr issue pull request github {work}"),
                hint: "Inspect linked PR / Issue in Session Summary.".into(),
                target: PaletteTarget::Command("summary".into()),
            });
        }

        // 7. Configured Multi-Role Patterns
        for pat in &state.pattern_rows {
            items.push(PaletteItem {
                group: "Patterns".into(),
                label: pat.name.clone(),
                badge: format!("{} steps", pat.steps.len()),
                command: None,
                aliases: format!(
                    "pattern patron team equipo {} {}",
                    pat.name, pat.description
                ),
                hint: pat.description.clone(),
                target: PaletteTarget::Command("patterns".into()),
            });
        }

        let has_dynamic = items.len() > static_len;
        let matches = (0..items.len()).collect();
        Self {
            query: String::new(),
            items,
            matches,
            selected: 0,
            has_dynamic,
        }
    }

    fn filter(&mut self) {
        self.selected = 0;
        let trimmed = self.query.trim();
        let command_mode = trimmed.starts_with(':');
        let query = normalize(trimmed.trim_start_matches(':'));
        if query.is_empty() {
            self.matches = (0..self.items.len()).collect();
            return;
        }
        let mut scored: Vec<(u32, usize)> = self
            .items
            .iter()
            .enumerate()
            .filter_map(|(idx, item)| {
                fuzzy_match_item(&query, item, command_mode).map(|score| (score, idx))
            })
            .collect();
        // Sort descending by fuzzy score, preserving original order on ties.
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        self.matches = scored.into_iter().map(|(_, idx)| idx).collect();
    }

    fn choose(&self, index: usize) -> Option<Action> {
        let &item_idx = self.matches.get(index)?;
        Some(self.items[item_idx].to_action())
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
                        self.query.clear();
                        self.filter();
                        return None;
                    }
                    _ => return None,
                },
                _ => return None,
            },
            _ => return None,
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        // Pressing Ctrl+Shift+P or Ctrl+K again toggles the palette closed (`10 §3.1`).
        if crate::focus::is_palette_escape_hatch(key)
            || (ctrl && matches!(key.code, Char('k' | 'K')))
        {
            return Some(Action::None);
        }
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
            Char('u') if ctrl => {
                self.query.clear();
                self.filter();
            }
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
        let title = if self.has_dynamic {
            " Palette (Ctrl+Shift+P) "
        } else {
            " Actions "
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .border_set(active_border_set(state))
            .border_style(accent)
            .title(title)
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
            if self.has_dynamic {
                "Search actions, threads, agents, worktrees..."
            } else {
                "Search actions...   Try chat, backlog or help"
            }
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
                Paragraph::new(" No results. Try ssh, tab, chat or fanout."),
                line(start),
            );
        }
        for (i, offset, &item_idx) in visible_rows(&self.matches, self.selected, rows) {
            let e = &self.items[item_idx];
            let selected = i == self.selected;
            let style = if selected {
                highlight
            } else {
                Style::default()
            };
            let marker = if selected { " > " } else { "   " };
            let rect = line(start + offset);
            let mut spans = vec![Span::raw(marker)];
            let prev_group = if i > 0 {
                Some(self.items[self.matches[i - 1]].group.as_str())
            } else {
                None
            };
            if inner.width >= 50 {
                spans.push(Span::styled(
                    format!(
                        "{:<12}",
                        if offset == 0 || prev_group != Some(e.group.as_str()) {
                            e.group.as_str()
                        } else {
                            ""
                        }
                    ),
                    if selected { style } else { accent },
                ));
            }
            let badge_w = Span::raw(&e.badge).width() + 2;
            let prefix_w = spans.iter().map(|s| s.width()).sum::<usize>();
            let label_room = usize::from(inner.width).saturating_sub(prefix_w + badge_w + 1);
            let label = if label_room >= 8 {
                fit_label(&e.label, label_room as u16)
            } else {
                e.label.clone()
            };
            spans.push(Span::raw(label));
            let left = Line::from(spans);
            let room = usize::from(inner.width).saturating_sub(left.width());
            frame.render_widget(Paragraph::new(left).style(style), rect);
            if Span::raw(&e.badge).width() + 2 <= room {
                let badge = format!("{} ", e.badge);
                frame.render_widget(
                    Paragraph::new(badge).right_aligned().style(style),
                    Rect::new(rect.right() - room as u16, rect.y, room as u16, 1),
                );
            }
            metrics.regions.push(HitRegion {
                rect,
                action: HitAction::ActionRow(i),
            });
        }
        if let Some(&item_idx) = self.matches.get(self.selected) {
            let e = &self.items[item_idx];
            let target = match e.command.as_deref() {
                Some("ws rename" | "ws close") => state.active_workspace.map(|id| id.to_string()),
                Some("tab rename" | "tab close") => state.active_tab.map(|id| id.to_string()),
                _ => None,
            };
            let hint = match target {
                Some(id) => format!(" [{id}] {}", e.hint),
                None => format!(" {}", e.hint),
            };
            frame.render_widget(
                Paragraph::new(fit_label(&hint, inner.width)).style(bold),
                line(inner.bottom() - 2),
            );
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
            ("fnt", PaletteCommand::OpenFanout),
            ("comparar", PaletteCommand::OpenFanout),
            ("race", PaletteCommand::OpenFanout),
            ("resumen", PaletteCommand::ToggleSummary),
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
