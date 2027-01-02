//! Focus routing, configurable tmux-style prefix, Neo-tree navigation, and LazyVim leader/command handling.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use poimen_config::KeymapConfig;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusMode {
    /// Keyboard input goes directly to the active shell (including `Ctrl+C`).
    Pty,
    /// Neo-tree / LazyVim navigation inside the Workspace & Agents sidebar.
    Nav,
    /// LazyVim / Vim `:` command bar input.
    Command,
    /// Neo-tree `/` live tree filter input.
    Filter,
    /// Reading the focused pane's history (`Ctrl-b /`). No key reaches the PTY.
    History,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    None,
    PrefixChanged(bool),
    LeaderChanged,
    SendPty(Vec<u8>),
    FocusPty,
    FocusNav,
    FocusAgent(poimen_domain::session::SessionId),
    FocusThread(poimen_protocol::v2::Uuid),
    SelectWorkspace(poimen_domain::topology::WorkspaceId),
    OpenActions,
    OpenCommandPalette,
    SubmitCommand(String),
    CancelCommand,
    OpenFilter,
    FilterUpdated(String),
    SelectNext,
    SelectPrev,
    TreeCollapse,
    TreeExpandOrFocus,
    TreeAdd,
    RenameSelected,
    RenameTab,
    RenameWorkspace,
    CloseSelected,
    CloseTab,
    CloseWorkspace,
    ApplyRename {
        target: String,
        name: String,
    },
    ToggleSidebar,
    ToggleSummary,
    SidebarToggleSettle,
    SidebarToggleSnooze,
    SidebarCyclePresentation,
    SidebarSetPresentation(crate::workspace_tree::SidebarPresentation),
    SidebarCycleGrouping,
    SidebarToggleHideSettled,
    SidebarToggleHideSnoozed,
    SidebarCycleHostFilter,
    NewSession,
    NewWorkspace,
    NewTab,
    NextTab,
    PrevTab,
    SelectTabIndex(usize),
    JumpNextAttention,
    ToggleReadOnly,
    OpenRolesOverlay,
    OpenSkillsOverlay,
    OpenChangesOverlay,
    OpenTasksOverlay,
    OpenMachinesOverlay,
    OpenNetwork,
    OpenSsh(Option<String>),
    OpenPluginsOverlay,
    OpenPatternsOverlay,
    OpenBacklogOverlay,
    OpenRunsOverlay,
    OpenEventsOverlay,
    OpenAccountsOverlay,
    OpenConfig(Option<String>),
    OpenFanout,
    OpenChat,
    OpenHelpOverlay,
    EnterHistory,
    /// Lines to move: positive goes up into older output.
    HistoryScroll(i32),
    /// `true` jumps to the oldest line, `false` back to the live bottom.
    HistoryEdge(bool),
    HistoryQuery(Option<String>),
    HistorySearch(String),
    /// `true` moves to the next older match.
    HistoryJump(bool),
    /// Enter, switch, or clear visual selection in `FocusMode::History` (`v`/`V`/`Esc`).
    HistoryVisual(Option<crate::selection::SelectionMode>),
    /// Move the visual copy-mode cursor inside `FocusMode::History`.
    HistoryCursor(crate::selection::HistoryCursorMove),
    /// Copy the active visual selection in `FocusMode::History` (`y` / `Enter`).
    HistoryYank,
    ExitHistory,
    StopSession,
    StopPane(poimen_domain::session::SessionId),
    SplitVertical,
    SplitHorizontal,
    /// Grow (`true`) or shrink the focused pane along the split axis (#462).
    ResizePane(crate::split::SplitAxis, bool),
    EqualizePanes,
    NextPane,
    ToggleZoom,
    ReloadConfig,
    QuitDetach,
}

#[derive(Debug, Clone)]
pub struct InputRouter {
    pub focus: FocusMode,
    pub prefix_armed: bool,
    /// Pending LazyVim `<Space>` leader sequence while in `NAV` mode (e.g. `""`, `" "`, `" w"`).
    pub leader_seq: String,
    /// Current `:` command input buffer when `focus == FocusMode::Command`.
    pub command_input: String,
    /// Current `/` filter buffer when `focus == FocusMode::Filter` (persisted until cleared).
    pub filter_input: String,
    // Bound once when the editor opens. A refresh can move the selected row.
    rename_target: Option<String>,
    /// The search typed after `/` in `FocusMode::History`.
    history_query: Option<String>,
    /// Whether visual copy-mode (`v`/`V`) is active inside `FocusMode::History`.
    history_visual: bool,
    keymap: KeymapConfig,
}

impl Default for InputRouter {
    fn default() -> Self {
        Self::from_keymap(KeymapConfig::default())
    }
}

impl InputRouter {
    pub fn from_keymap(keymap: KeymapConfig) -> Self {
        Self {
            focus: FocusMode::Pty,
            prefix_armed: false,
            leader_seq: String::new(),
            command_input: String::new(),
            filter_input: String::new(),
            rename_target: None,
            history_query: None,
            history_visual: false,
            keymap,
        }
    }

    pub(crate) fn edit_label(&mut self, target: String, label: Option<String>) {
        self.prefix_armed = false;
        self.leader_seq.clear();
        self.rename_target = Some(target);
        self.command_input = label.unwrap_or_default();
        self.focus = FocusMode::Command;
    }

    pub(crate) fn rename_target(&self) -> Option<&str> {
        self.rename_target.as_deref()
    }

    pub(crate) fn editing_label(&self) -> bool {
        self.rename_target.is_some()
    }

    pub(crate) fn command_line(&self) -> String {
        match &self.rename_target {
            Some(id) => format!("rename {id} {}", self.command_input),
            None => self.command_input.clone(),
        }
    }

    pub fn set_keymap(&mut self, keymap: KeymapConfig) {
        self.keymap = keymap;
        self.prefix_armed = false;
        self.leader_seq.clear();
    }

    pub fn keymap(&self) -> &KeymapConfig {
        &self.keymap
    }

    pub fn leader_armed(&self) -> bool {
        !self.leader_seq.is_empty()
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> Action {
        if key.kind == KeyEventKind::Release {
            return Action::None;
        }
        // Contract `10 §2.1 & §3.1` Level 1 Escape Hatch: `Ctrl+Shift+P` opens Universal Palette
        // from any focus scope while preserving plain `Ctrl+P` for `06.2 Files` Quick File Open.
        if is_palette_escape_hatch(key) {
            self.prefix_armed = false;
            self.leader_seq.clear();
            return Action::OpenActions;
        }
        match self.focus {
            FocusMode::Pty => self.handle_pty_key(key),
            FocusMode::Nav => self.handle_nav_key(key),
            FocusMode::Command => self.handle_command_key(key),
            FocusMode::Filter => self.handle_filter_key(key),
            FocusMode::History => self.handle_history_key(key),
        }
    }

    /// Open the history view of the focused pane.
    pub fn enter_history(&mut self) -> Action {
        self.prefix_armed = false;
        self.history_query = None;
        self.history_visual = false;
        self.focus = FocusMode::History;
        Action::EnterHistory
    }

    pub fn set_history_visual(&mut self, active: bool) {
        self.history_visual = active;
    }

    fn handle_history_key(&mut self, key: KeyEvent) -> Action {
        use crate::selection::{HistoryCursorMove, SelectionMode};
        if let Some(query) = &mut self.history_query {
            match key.code {
                KeyCode::Esc => self.history_query = None,
                KeyCode::Enter => {
                    let q = self.history_query.take().unwrap_or_default();
                    return if q.is_empty() {
                        Action::HistoryQuery(None)
                    } else {
                        Action::HistorySearch(q)
                    };
                }
                KeyCode::Backspace => {
                    query.pop();
                }
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    query.clear()
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => query.push(c),
                _ => {}
            }
            return Action::HistoryQuery(self.history_query.clone());
        }
        let page = 10;
        if self.history_visual {
            match key.code {
                KeyCode::Esc => {
                    self.history_visual = false;
                    return Action::HistoryVisual(None);
                }
                KeyCode::Char('y') | KeyCode::Enter => {
                    self.history_visual = false;
                    return Action::HistoryYank;
                }
                KeyCode::Char('v') => return Action::HistoryVisual(Some(SelectionMode::Char)),
                KeyCode::Char('V') => return Action::HistoryVisual(Some(SelectionMode::Line)),
                KeyCode::Left | KeyCode::Char('h') => {
                    return Action::HistoryCursor(HistoryCursorMove::Left);
                }
                KeyCode::Right | KeyCode::Char('l') => {
                    return Action::HistoryCursor(HistoryCursorMove::Right);
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    return Action::HistoryCursor(HistoryCursorMove::Up);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    return Action::HistoryCursor(HistoryCursorMove::Down);
                }
                KeyCode::Char('0') | KeyCode::Home => {
                    return Action::HistoryCursor(HistoryCursorMove::LineStart);
                }
                KeyCode::Char('$') | KeyCode::End => {
                    return Action::HistoryCursor(HistoryCursorMove::LineEnd);
                }
                KeyCode::Char('w') => return Action::HistoryCursor(HistoryCursorMove::WordForward),
                KeyCode::Char('b') => return Action::HistoryCursor(HistoryCursorMove::WordBack),
                _ => {}
            }
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.history_visual = false;
                self.focus = FocusMode::Pty;
                Action::ExitHistory
            }
            KeyCode::Char('v') => {
                self.history_visual = true;
                Action::HistoryVisual(Some(SelectionMode::Char))
            }
            KeyCode::Char('V') => {
                self.history_visual = true;
                Action::HistoryVisual(Some(SelectionMode::Line))
            }
            KeyCode::PageUp => Action::HistoryScroll(page),
            KeyCode::PageDown => Action::HistoryScroll(-page),
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                Action::HistoryScroll(page)
            }
            KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                Action::HistoryScroll(-page)
            }
            KeyCode::Up | KeyCode::Char('k') => Action::HistoryScroll(1),
            KeyCode::Down | KeyCode::Char('j') => Action::HistoryScroll(-1),
            KeyCode::Home | KeyCode::Char('g') => Action::HistoryEdge(true),
            KeyCode::End | KeyCode::Char('G') => Action::HistoryEdge(false),
            KeyCode::Char('/') => {
                self.history_query = Some(String::new());
                Action::HistoryQuery(Some(String::new()))
            }
            KeyCode::Char('n') => Action::HistoryJump(true),
            KeyCode::Char('N') => Action::HistoryJump(false),
            _ => Action::None,
        }
    }

    pub fn matches_prefix(&self, key: KeyEvent) -> bool {
        if !key.modifiers.contains(KeyModifiers::CONTROL) {
            return false;
        }
        if self.keymap.prefix == "ctrl-space" {
            return matches!(key.code, KeyCode::Char(' '));
        }
        if let Some(rest) = self.keymap.prefix.strip_prefix("ctrl-")
            && let Some(target) = rest.chars().next()
        {
            return matches!(key.code, KeyCode::Char(c) if c.eq_ignore_ascii_case(&target));
        }
        false
    }

    fn prefix_literal_byte(&self) -> u8 {
        if self.keymap.prefix == "ctrl-space" {
            return 0x00;
        }
        if let Some(rest) = self.keymap.prefix.strip_prefix("ctrl-")
            && let Some(c) = rest.chars().next()
            && let Some(b) = ctrl_byte(c)
        {
            return b;
        }
        0x02
    }

    fn handle_pty_key(&mut self, key: KeyEvent) -> Action {
        let is_prefix = self.matches_prefix(key);

        if self.prefix_armed {
            self.prefix_armed = false;
            if is_prefix {
                // Pressing the prefix twice forwards the literal control byte to the shell.
                return Action::SendPty(vec![self.prefix_literal_byte()]);
            }
            // These shifted shortcuts must precede case-insensitive pane bindings.
            match key.code {
                KeyCode::Char(' ') => return Action::OpenActions,
                KeyCode::Char('T') => return Action::RenameTab,
                KeyCode::Char('X') => return Action::CloseTab,
                KeyCode::Char('D') => return Action::CloseWorkspace,
                _ => {}
            }
            if matches_binding(key.code, &self.keymap.new_session) {
                return Action::NewSession;
            }
            if matches_binding(key.code, &self.keymap.detach) {
                return Action::QuitDetach;
            }
            if matches_binding(key.code, &self.keymap.toggle_sidebar) {
                return Action::ToggleSidebar;
            }
            if matches_binding(key.code, &self.keymap.focus_nav)
                || matches!(key.code, KeyCode::Left)
            {
                self.focus = FocusMode::Nav;
                return Action::FocusNav;
            }
            if matches_binding(key.code, &self.keymap.next_session)
                || matches!(key.code, KeyCode::Down)
            {
                return Action::SelectNext;
            }
            if matches_binding(key.code, &self.keymap.prev_session)
                || matches!(key.code, KeyCode::Up)
            {
                return Action::SelectPrev;
            }
            if matches_binding(key.code, &self.keymap.stop_session) {
                return Action::StopSession;
            }
            if matches_binding(key.code, &self.keymap.split_vertical) {
                return Action::SplitVertical;
            }
            if matches_binding(key.code, &self.keymap.split_horizontal) {
                return Action::SplitHorizontal;
            }
            if matches_binding(key.code, &self.keymap.next_pane) {
                return Action::NextPane;
            }
            if matches_binding(key.code, &self.keymap.zoom_pane) {
                return Action::ToggleZoom;
            }
            if matches_binding(key.code, &self.keymap.reload_config) {
                return Action::ReloadConfig;
            }
            return match key.code {
                KeyCode::Char('e') => {
                    self.focus = FocusMode::Nav;
                    Action::FocusNav
                }
                KeyCode::Char(':') => {
                    self.command_input.clear();
                    self.focus = FocusMode::Command;
                    Action::OpenCommandPalette
                }
                KeyCode::Char('t' | 'c') => Action::NewTab,
                KeyCode::Char('W') => Action::NewWorkspace,
                KeyCode::Char(']' | 'L') => Action::NextTab,
                KeyCode::Char('[' | 'H') => Action::PrevTab,
                KeyCode::Char('!') => Action::JumpNextAttention,
                KeyCode::Char('i') => Action::ToggleSummary,
                KeyCode::Char('/') => self.enter_history(),
                KeyCode::PageUp => {
                    self.enter_history();
                    Action::HistoryScroll(10)
                }
                KeyCode::Char('>') => Action::ResizePane(crate::split::SplitAxis::Vertical, true),
                KeyCode::Char('<') => Action::ResizePane(crate::split::SplitAxis::Vertical, false),
                KeyCode::Char('+') => Action::ResizePane(crate::split::SplitAxis::Horizontal, true),
                KeyCode::Char('-') => {
                    Action::ResizePane(crate::split::SplitAxis::Horizontal, false)
                }
                KeyCode::Char('=') => Action::EqualizePanes,
                KeyCode::Char('l') => Action::ToggleReadOnly,
                KeyCode::Char(d @ '1'..='9') => Action::SelectTabIndex((d as u8 - b'1') as usize),
                KeyCode::Char('q') => Action::QuitDetach,
                _ => Action::PrefixChanged(false),
            };
        }

        if is_prefix {
            self.prefix_armed = true;
            return Action::PrefixChanged(true);
        }

        // Contract 05 §2: Ctrl+I opens/closes Session Summary (in terminals that distinguish
        // Ctrl+I from Tab; Ctrl-b i works in every terminal without stealing shell Tab).
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('i') | KeyCode::Char('I'))
        {
            return Action::ToggleSummary;
        }

        // Contract 10 §3.5 universal PTY Escape Hatch: Ctrl+\ exits PTY focus into NAV
        // while keeping Esc and Ctrl+C untouched for inner programs (vim/nvim/k9s).
        // Note: standard Unix terminals send byte 0x1c for Ctrl+\ which crossterm parses as
        // `KeyCode::Char('4') + CONTROL`, while Kitty keyboard protocol sends `Char('\\') + CONTROL`.
        // Use `:send-sigquit` from the command palette to forward literal Ctrl+\ (0x1c).
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('\\') | KeyCode::Char('4'))
        {
            self.focus = FocusMode::Nav;
            self.prefix_armed = false;
            return Action::FocusNav;
        }

        let bytes = encode_key_event(key);
        if bytes.is_empty() {
            Action::None
        } else {
            Action::SendPty(bytes)
        }
    }

    fn handle_nav_key(&mut self, key: KeyEvent) -> Action {
        // The rename editor returns to NAV. Keep the same prefix shortcuts
        // there, without ever forwarding a doubled prefix into the shell.
        let prefix = self.matches_prefix(key);
        if self.prefix_armed && prefix {
            self.prefix_armed = false;
            return Action::PrefixChanged(false);
        }
        if self.prefix_armed || prefix {
            self.leader_seq.clear();
            return self.handle_pty_key(key);
        }

        // Handle LazyVim `<Space>` leader sequences in NAV mode.
        if !self.leader_seq.is_empty() {
            return self.handle_leader_key(key);
        }

        // Contract `02 §3.2`: Ctrl+1 / Ctrl+2 / Ctrl+3 switch Sidebar presentation in NAV;
        // Contract `05 §2`: Ctrl+I opens/closes Session Summary.
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('1') => {
                    return Action::SidebarSetPresentation(
                        crate::workspace_tree::SidebarPresentation::AllProjects,
                    );
                }
                KeyCode::Char('2') => {
                    return Action::SidebarSetPresentation(
                        crate::workspace_tree::SidebarPresentation::SingleProject,
                    );
                }
                KeyCode::Char('3') => {
                    return Action::SidebarSetPresentation(
                        crate::workspace_tree::SidebarPresentation::ProjectRail,
                    );
                }
                KeyCode::Char('k') | KeyCode::Char('K') => {
                    return Action::OpenActions;
                }
                KeyCode::Char('i') | KeyCode::Char('I') => {
                    return Action::ToggleSummary;
                }
                KeyCode::Char(',') => {
                    return Action::OpenConfig(None);
                }
                _ => {}
            }
        }

        // Case-sensitive Neo-tree & LazyVim shortcuts checked before case-insensitive keymap matches.
        match key.code {
            KeyCode::Char(' ') => {
                self.leader_seq = " ".to_string();
                return Action::LeaderChanged;
            }
            KeyCode::Char(':') => {
                self.command_input.clear();
                self.focus = FocusMode::Command;
                return Action::OpenCommandPalette;
            }
            KeyCode::Char('/') => {
                self.focus = FocusMode::Filter;
                return Action::OpenFilter;
            }
            KeyCode::Char('s') => return Action::SidebarToggleSettle,
            KeyCode::Char('Z') => return Action::SidebarToggleSnooze,
            KeyCode::Char('v') => return Action::SidebarCyclePresentation,
            KeyCode::Char('g') => return Action::SidebarCycleGrouping,
            KeyCode::Char('f') => return Action::SidebarToggleHideSettled,
            KeyCode::Char('F') => return Action::SidebarToggleHideSnoozed,
            KeyCode::Char('O') => return Action::SidebarCycleHostFilter,
            KeyCode::Char('W') => return Action::NewWorkspace,
            KeyCode::Char('R') => return Action::OpenRolesOverlay,
            KeyCode::Char('S') => return Action::OpenSkillsOverlay,
            KeyCode::Char('G') => return Action::OpenChangesOverlay,
            KeyCode::Char('T') => return Action::OpenTasksOverlay,
            KeyCode::Char('M') => return Action::OpenMachinesOverlay,
            KeyCode::Char('N') => return Action::OpenNetwork,
            KeyCode::Char('P') => return Action::OpenPatternsOverlay,
            KeyCode::Char('B') => return Action::OpenBacklogOverlay,
            KeyCode::Char('U') => return Action::OpenRunsOverlay,
            KeyCode::Char('E') => return Action::OpenEventsOverlay,
            KeyCode::Char('C') => return Action::OpenChat,
            KeyCode::Char('i') => return Action::ToggleSummary,
            KeyCode::Char('?') => return Action::OpenHelpOverlay,
            KeyCode::Char('H' | '[') => return Action::PrevTab,
            KeyCode::Char('L' | ']') => return Action::NextTab,
            KeyCode::Char('!') => return Action::JumpNextAttention,
            KeyCode::Char(d @ '1'..='9') => {
                return Action::SelectTabIndex((d as u8 - b'1') as usize);
            }
            KeyCode::Char('h') | KeyCode::Left => return Action::TreeCollapse,
            KeyCode::Char('a') => return Action::TreeAdd,
            KeyCode::F(1) => return Action::OpenActions,
            KeyCode::F(2) => return Action::RenameSelected,
            KeyCode::Delete => return Action::CloseSelected,
            KeyCode::Char('t') => return Action::NewTab,
            _ => {}
        }

        if matches_binding(key.code, &self.keymap.prev_session) || matches!(key.code, KeyCode::Up) {
            return Action::SelectPrev;
        }
        if matches_binding(key.code, &self.keymap.next_session) || matches!(key.code, KeyCode::Down)
        {
            return Action::SelectNext;
        }
        if matches_binding(key.code, &self.keymap.new_session) {
            return Action::NewSession;
        }
        if matches_binding(key.code, &self.keymap.toggle_sidebar) {
            return Action::ToggleSidebar;
        }
        if matches_binding(key.code, &self.keymap.stop_session) {
            return Action::StopSession;
        }
        if matches_binding(key.code, &self.keymap.split_vertical) {
            return Action::SplitVertical;
        }
        if matches_binding(key.code, &self.keymap.split_horizontal) {
            return Action::SplitHorizontal;
        }
        if matches_binding(key.code, &self.keymap.zoom_pane) {
            return Action::ToggleZoom;
        }
        if matches_binding(key.code, &self.keymap.reload_config) {
            return Action::ReloadConfig;
        }
        if matches_binding(key.code, &self.keymap.detach) {
            return Action::QuitDetach;
        }
        match key.code {
            KeyCode::Char('l') | KeyCode::Right => Action::TreeExpandOrFocus,
            KeyCode::Enter | KeyCode::Esc | KeyCode::Tab => {
                self.focus = FocusMode::Pty;
                Action::FocusPty
            }
            KeyCode::Char('q') => Action::QuitDetach,
            _ => Action::None,
        }
    }

    fn handle_leader_key(&mut self, key: KeyEvent) -> Action {
        let KeyCode::Char(ch) = key.code else {
            self.leader_seq.clear();
            return Action::LeaderChanged;
        };
        let seq = self.leader_seq.as_str();
        match (seq, ch) {
            (" ", 'e') => {
                self.leader_seq.clear();
                Action::ToggleSidebar
            }
            (" ", 'i') => {
                self.leader_seq.clear();
                Action::ToggleSummary
            }
            (" ", 'w') => {
                self.leader_seq = " w".to_string();
                Action::LeaderChanged
            }
            (" ", 't') => {
                self.leader_seq = " t".to_string();
                Action::LeaderChanged
            }
            (" ", 'a') => {
                self.leader_seq = " a".to_string();
                Action::LeaderChanged
            }
            (" ", 'c') => {
                self.leader_seq = " c".to_string();
                Action::LeaderChanged
            }
            (" ", 'r') => {
                self.leader_seq = " r".to_string();
                Action::LeaderChanged
            }
            (" ", 's') => {
                self.leader_seq = " s".to_string();
                Action::LeaderChanged
            }
            (" ", 'g') => {
                self.leader_seq = " g".to_string();
                Action::LeaderChanged
            }
            (" ", 'l') => {
                self.leader_seq.clear();
                Action::OpenTasksOverlay
            }
            (" ", 'm') => {
                self.leader_seq.clear();
                Action::OpenMachinesOverlay
            }
            (" ", 'p') => {
                self.leader_seq.clear();
                Action::OpenPatternsOverlay
            }
            (" g", 'd' | 's') => {
                self.leader_seq.clear();
                Action::OpenChangesOverlay
            }
            (" r", 'r') => {
                self.leader_seq.clear();
                Action::RenameSelected
            }
            (" r", 'l') => {
                self.leader_seq.clear();
                Action::OpenRolesOverlay
            }
            (" r", 'n') => {
                self.leader_seq.clear();
                self.command_input = "role new ".to_string();
                self.focus = FocusMode::Command;
                Action::OpenCommandPalette
            }
            (" r", 's') => {
                self.leader_seq.clear();
                self.command_input = "spawn ".to_string();
                self.focus = FocusMode::Command;
                Action::OpenCommandPalette
            }
            (" s", 'l') => {
                self.leader_seq.clear();
                Action::OpenSkillsOverlay
            }
            (" s", 'n') => {
                self.leader_seq.clear();
                self.command_input = "skill new ".to_string();
                self.focus = FocusMode::Command;
                Action::OpenCommandPalette
            }
            (" s", 'a') => {
                self.leader_seq.clear();
                self.command_input = "skill add ".to_string();
                self.focus = FocusMode::Command;
                Action::OpenCommandPalette
            }
            (" w", 'v') => {
                self.leader_seq.clear();
                self.focus = FocusMode::Pty;
                Action::SplitVertical
            }
            (" w", 's') => {
                self.leader_seq.clear();
                self.focus = FocusMode::Pty;
                Action::SplitHorizontal
            }
            (" w", 'w') => {
                self.leader_seq.clear();
                self.focus = FocusMode::Pty;
                Action::NextPane
            }
            (" w", 'z') => {
                self.leader_seq.clear();
                self.focus = FocusMode::Pty;
                Action::ToggleZoom
            }
            (" w", 'n') => {
                self.leader_seq.clear();
                Action::NewWorkspace
            }
            (" w", 'q') => {
                self.leader_seq.clear();
                Action::StopSession
            }
            (" t", 'r' | 'x') | (" w", 'x') => {
                let action = match (seq, ch) {
                    (" t", 'r') => Action::RenameTab,
                    (" t", _) => Action::CloseTab,
                    _ => Action::CloseWorkspace,
                };
                self.leader_seq.clear();
                action
            }
            (" t", 'n') => {
                self.leader_seq.clear();
                Action::NewTab
            }
            (" t", 'l') => {
                self.leader_seq.clear();
                Action::NextTab
            }
            (" t", 'h') => {
                self.leader_seq.clear();
                Action::PrevTab
            }
            (" a", 'n') => {
                self.leader_seq.clear();
                Action::JumpNextAttention
            }
            (" a", 'l') => {
                self.leader_seq.clear();
                Action::ToggleReadOnly
            }
            (" c", 'r') => {
                self.leader_seq.clear();
                Action::ReloadConfig
            }
            _ => {
                self.leader_seq.clear();
                Action::LeaderChanged
            }
        }
    }

    fn handle_command_key(&mut self, key: KeyEvent) -> Action {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if key.code == KeyCode::Esc || (ctrl && key.code == KeyCode::Char('c')) {
            self.command_input.clear();
            self.focus = if self.rename_target.take().is_some() {
                FocusMode::Nav
            } else {
                FocusMode::Pty
            };
            return Action::CancelCommand;
        }
        match key.code {
            KeyCode::Enter => {
                let cmd = std::mem::take(&mut self.command_input);
                if let Some(target) = self.rename_target.take() {
                    self.focus = FocusMode::Nav;
                    return Action::ApplyRename { target, name: cmd };
                }
                self.focus = FocusMode::Pty;
                Action::SubmitCommand(cmd)
            }
            KeyCode::Char('u') if ctrl && self.editing_label() => {
                self.command_input.clear();
                Action::None
            }
            KeyCode::Backspace => {
                self.command_input.pop();
                Action::None
            }
            KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.command_input.push(ch);
                Action::None
            }
            _ => Action::None,
        }
    }

    fn handle_filter_key(&mut self, key: KeyEvent) -> Action {
        match key.code {
            KeyCode::Esc => {
                self.filter_input.clear();
                self.focus = FocusMode::Nav;
                Action::FilterUpdated(String::new())
            }
            KeyCode::Enter => {
                self.focus = FocusMode::Nav;
                Action::FilterUpdated(self.filter_input.clone())
            }
            KeyCode::Backspace => {
                self.filter_input.pop();
                Action::FilterUpdated(self.filter_input.clone())
            }
            KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.filter_input.push(ch);
                Action::FilterUpdated(self.filter_input.clone())
            }
            _ => Action::None,
        }
    }
}

/// Level 1 Escape Hatch (`10 §2.1 & §3.1`): `Ctrl+Shift+P` opens Universal Palette everywhere,
/// strictly leaving plain `Ctrl+P` untouched for `06.2 Files` Quick File Open (#629).
pub fn is_palette_escape_hatch(key: KeyEvent) -> bool {
    key.kind != KeyEventKind::Release
        && key.modifiers.contains(KeyModifiers::CONTROL)
        && key.modifiers.contains(KeyModifiers::SHIFT)
        && matches!(key.code, KeyCode::Char('p' | 'P'))
}

fn matches_binding(code: KeyCode, spec: &str) -> bool {
    match spec {
        "tab" => matches!(code, KeyCode::Tab),
        "left" => matches!(code, KeyCode::Left),
        "right" => matches!(code, KeyCode::Right),
        "up" => matches!(code, KeyCode::Up),
        "down" => matches!(code, KeyCode::Down),
        "enter" => matches!(code, KeyCode::Enter),
        "esc" => matches!(code, KeyCode::Esc),
        s => s
            .chars()
            .next()
            .is_some_and(|ch| matches!(code, KeyCode::Char(c) if c.eq_ignore_ascii_case(&ch))),
    }
}

/// Standard xterm modifier parameter (`1 + shift(1) + alt(2) + ctrl(4)`), or `None` when unmodified.
fn xterm_modifier_param(modifiers: KeyModifiers) -> Option<u8> {
    let mut bits = 0u8;
    if modifiers.contains(KeyModifiers::SHIFT) {
        bits |= 1;
    }
    if modifiers.contains(KeyModifiers::ALT) {
        bits |= 2;
    }
    if modifiers.contains(KeyModifiers::CONTROL) {
        bits |= 4;
    }
    (bits != 0).then_some(bits + 1)
}

fn push_csi_final(out: &mut Vec<u8>, modifiers: KeyModifiers, final_byte: u8) {
    match xterm_modifier_param(modifiers) {
        Some(m) => out.extend_from_slice(format!("\x1b[1;{m}{}", final_byte as char).as_bytes()),
        None => out.extend_from_slice(&[0x1b, b'[', final_byte]),
    }
}

fn push_csi_tilde(out: &mut Vec<u8>, modifiers: KeyModifiers, code: u8) {
    match xterm_modifier_param(modifiers) {
        Some(m) => out.extend_from_slice(format!("\x1b[{code};{m}~").as_bytes()),
        None => out.extend_from_slice(format!("\x1b[{code}~").as_bytes()),
    }
}

fn push_ss3_or_csi(out: &mut Vec<u8>, modifiers: KeyModifiers, final_byte: u8) {
    match xterm_modifier_param(modifiers) {
        Some(m) => out.extend_from_slice(format!("\x1b[1;{m}{}", final_byte as char).as_bytes()),
        None => out.extend_from_slice(&[0x1b, b'O', final_byte]),
    }
}

/// Encode a crossterm `KeyEvent` into VT/xterm/CSI-u input bytes for the PTY (#639).
pub fn encode_key_event(key: KeyEvent) -> Vec<u8> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    let mut out = Vec::new();
    match key.code {
        KeyCode::Char(c) => {
            if alt {
                out.push(0x1b);
            }
            if ctrl {
                if let Some(b) = ctrl_byte(c) {
                    out.push(b);
                } else if let Some(m) = xterm_modifier_param(key.modifiers) {
                    out.extend_from_slice(format!("\x1b[{};{m}u", c as u32).as_bytes());
                }
            } else {
                let mut buf = [0u8; 4];
                out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            }
        }
        KeyCode::Enter => {
            if shift || ctrl {
                if let Some(m) = xterm_modifier_param(key.modifiers) {
                    out.extend_from_slice(format!("\x1b[13;{m}u").as_bytes());
                } else {
                    out.push(b'\r');
                }
            } else {
                if alt {
                    out.push(0x1b);
                }
                out.push(b'\r');
            }
        }
        KeyCode::Backspace => {
            if ctrl && !alt && !shift {
                out.push(0x08);
            } else if ctrl || shift {
                if let Some(m) = xterm_modifier_param(key.modifiers) {
                    out.extend_from_slice(format!("\x1b[127;{m}u").as_bytes());
                } else {
                    out.push(0x7f);
                }
            } else {
                if alt {
                    out.push(0x1b);
                }
                out.push(0x7f);
            }
        }
        KeyCode::Tab => {
            if ctrl || alt {
                if let Some(m) = xterm_modifier_param(key.modifiers) {
                    out.extend_from_slice(format!("\x1b[9;{m}u").as_bytes());
                }
            } else if shift {
                out.extend_from_slice(b"\x1b[Z");
            } else {
                out.push(b'\t');
            }
        }
        KeyCode::BackTab => {
            if ctrl || alt {
                if let Some(m) = xterm_modifier_param(key.modifiers | KeyModifiers::SHIFT) {
                    out.extend_from_slice(format!("\x1b[9;{m}u").as_bytes());
                }
            } else {
                out.extend_from_slice(b"\x1b[Z");
            }
        }
        KeyCode::Esc => {
            if ctrl || alt || shift {
                if let Some(m) = xterm_modifier_param(key.modifiers) {
                    out.extend_from_slice(format!("\x1b[27;{m}u").as_bytes());
                }
            } else {
                out.push(0x1b);
            }
        }
        KeyCode::Up => push_csi_final(&mut out, key.modifiers, b'A'),
        KeyCode::Down => push_csi_final(&mut out, key.modifiers, b'B'),
        KeyCode::Right => push_csi_final(&mut out, key.modifiers, b'C'),
        KeyCode::Left => push_csi_final(&mut out, key.modifiers, b'D'),
        KeyCode::Home => push_csi_final(&mut out, key.modifiers, b'H'),
        KeyCode::End => push_csi_final(&mut out, key.modifiers, b'F'),
        KeyCode::Insert => push_csi_tilde(&mut out, key.modifiers, 2),
        KeyCode::Delete => push_csi_tilde(&mut out, key.modifiers, 3),
        KeyCode::PageUp => push_csi_tilde(&mut out, key.modifiers, 5),
        KeyCode::PageDown => push_csi_tilde(&mut out, key.modifiers, 6),
        KeyCode::F(n) => match n {
            1 => push_ss3_or_csi(&mut out, key.modifiers, b'P'),
            2 => push_ss3_or_csi(&mut out, key.modifiers, b'Q'),
            3 => push_ss3_or_csi(&mut out, key.modifiers, b'R'),
            4 => push_ss3_or_csi(&mut out, key.modifiers, b'S'),
            5 => push_csi_tilde(&mut out, key.modifiers, 15),
            6 => push_csi_tilde(&mut out, key.modifiers, 17),
            7 => push_csi_tilde(&mut out, key.modifiers, 18),
            8 => push_csi_tilde(&mut out, key.modifiers, 19),
            9 => push_csi_tilde(&mut out, key.modifiers, 20),
            10 => push_csi_tilde(&mut out, key.modifiers, 21),
            11 => push_csi_tilde(&mut out, key.modifiers, 23),
            12 => push_csi_tilde(&mut out, key.modifiers, 24),
            _ => {}
        },
        _ => {}
    }
    out
}

fn ctrl_byte(c: char) -> Option<u8> {
    match c {
        '@' | ' ' => Some(0x00),
        'a'..='z' => Some((c as u8) - b'a' + 1),
        'A'..='Z' => Some((c as u8) - b'A' + 1),
        '[' => Some(0x1b),
        '\\' => Some(0x1c),
        ']' => Some(0x1d),
        '^' => Some(0x1e),
        '_' | '/' => Some(0x1f),
        '?' => Some(0x7f),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn label_editing_keeps_the_target_and_cancel_restores_navigation() {
        let mut router = InputRouter::default();
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        router.edit_label("w1:t2".into(), Some("old".into()));
        assert_eq!(router.command_line(), "rename w1:t2 old");
        assert_eq!(router.handle_key(key(KeyCode::Esc)), Action::CancelCommand);
        assert_eq!(router.focus, FocusMode::Nav);
        assert!(!router.editing_label());
        assert_eq!(
            router.handle_key(key(KeyCode::Char(':'))),
            Action::OpenCommandPalette
        );
        assert_eq!(
            router.handle_key(key(KeyCode::Enter)),
            Action::SubmitCommand(String::new())
        );
        router.edit_label("w2:p5".into(), None);
        router.handle_key(key(KeyCode::Backspace));
        for ch in "tab build".chars() {
            router.handle_key(key(KeyCode::Char(ch)));
        }
        assert_eq!(
            router.handle_key(key(KeyCode::Enter)),
            Action::ApplyRename {
                target: "w2:p5".into(),
                name: "tab build".into()
            }
        );
        assert_eq!(router.focus, FocusMode::Nav);
    }

    #[test]
    fn history_mode_never_writes_to_the_pty_and_searches_on_enter() {
        let mut router = InputRouter::default();
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let ctrl = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
        assert_eq!(router.handle_key(ctrl('b')), Action::PrefixChanged(true));
        assert_eq!(
            router.handle_key(key(KeyCode::Char('/'))),
            Action::EnterHistory
        );
        assert_eq!(router.focus, FocusMode::History);

        // Every ordinary key, Ctrl-c and the prefix included, stays in the view.
        let mut keys: Vec<KeyEvent> = "abcxyz019 ;!"
            .chars()
            .map(|c| key(KeyCode::Char(c)))
            .collect();
        keys.extend([ctrl('c'), ctrl('b'), key(KeyCode::Enter), key(KeyCode::Tab)]);
        for k in keys {
            assert!(!matches!(router.handle_key(k), Action::SendPty(_)), "{k:?}");
            assert_eq!(router.focus, FocusMode::History);
        }
        assert_eq!(
            router.handle_key(key(KeyCode::PageUp)),
            Action::HistoryScroll(10)
        );
        assert_eq!(
            router.handle_key(key(KeyCode::Char('j'))),
            Action::HistoryScroll(-1)
        );
        assert_eq!(
            router.handle_key(key(KeyCode::Char('g'))),
            Action::HistoryEdge(true)
        );
        assert_eq!(
            router.handle_key(key(KeyCode::Char('n'))),
            Action::HistoryJump(true)
        );

        // `/` types a search; letters are text, not commands, until Enter.
        router.handle_key(key(KeyCode::Char('/')));
        for c in "err q".chars() {
            router.handle_key(key(KeyCode::Char(c)));
        }
        assert_eq!(router.focus, FocusMode::History);
        assert_eq!(
            router.handle_key(key(KeyCode::Backspace)),
            Action::HistoryQuery(Some("err ".into()))
        );
        assert_eq!(
            router.handle_key(key(KeyCode::Enter)),
            Action::HistorySearch("err ".into())
        );
        // An empty search just closes the prompt.
        router.handle_key(key(KeyCode::Char('/')));
        assert_eq!(
            router.handle_key(key(KeyCode::Enter)),
            Action::HistoryQuery(None)
        );

        assert_eq!(router.handle_key(key(KeyCode::Esc)), Action::ExitHistory);
        assert_eq!(router.focus, FocusMode::Pty);
        assert_eq!(
            router.handle_key(key(KeyCode::Char('a'))),
            Action::SendPty(b"a".to_vec())
        );
    }

    #[test]
    fn prefix_resize_keys_map_to_pane_actions() {
        use crate::split::SplitAxis::{Horizontal, Vertical};
        let mut router = InputRouter::default();
        let ctrl_b = KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL);
        for (c, want) in [
            ('>', Action::ResizePane(Vertical, true)),
            ('<', Action::ResizePane(Vertical, false)),
            ('+', Action::ResizePane(Horizontal, true)),
            ('-', Action::ResizePane(Horizontal, false)),
            ('=', Action::EqualizePanes),
        ] {
            router.handle_key(ctrl_b);
            let got = router.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::SHIFT));
            assert_eq!(got, want, "{c}");
            assert_eq!(router.focus, FocusMode::Pty);
        }
    }

    #[test]
    fn encode_key_event_preserves_xterm_modifiers_and_csi_u_enter() {
        let enc = |code, mods| encode_key_event(KeyEvent::new(code, mods));
        // Unmodified keys stay backward compatible.
        assert_eq!(enc(KeyCode::Enter, KeyModifiers::NONE), b"\r");
        assert_eq!(enc(KeyCode::Enter, KeyModifiers::ALT), b"\x1b\r");
        assert_eq!(enc(KeyCode::Up, KeyModifiers::NONE), b"\x1b[A");
        assert_eq!(enc(KeyCode::F(1), KeyModifiers::NONE), b"\x1bOP");
        assert_eq!(enc(KeyCode::Delete, KeyModifiers::NONE), b"\x1b[3~");

        // Modified Enter uses CSI-u so Claude Code / OpenCode / Codex / Neovim see Shift+Enter.
        assert_eq!(enc(KeyCode::Enter, KeyModifiers::SHIFT), b"\x1b[13;2u");
        assert_eq!(enc(KeyCode::Enter, KeyModifiers::CONTROL), b"\x1b[13;5u");
        assert_eq!(
            enc(KeyCode::Enter, KeyModifiers::CONTROL | KeyModifiers::SHIFT),
            b"\x1b[13;6u"
        );

        // Modified arrows, Home/End, Delete, PageUp, F-keys emit xterm modifier codes.
        assert_eq!(enc(KeyCode::Left, KeyModifiers::CONTROL), b"\x1b[1;5D");
        assert_eq!(enc(KeyCode::Right, KeyModifiers::CONTROL), b"\x1b[1;5C");
        assert_eq!(enc(KeyCode::Up, KeyModifiers::SHIFT), b"\x1b[1;2A");
        assert_eq!(enc(KeyCode::Down, KeyModifiers::ALT), b"\x1b[1;3B");
        assert_eq!(enc(KeyCode::Home, KeyModifiers::CONTROL), b"\x1b[1;5H");
        assert_eq!(enc(KeyCode::End, KeyModifiers::SHIFT), b"\x1b[1;2F");
        assert_eq!(enc(KeyCode::Delete, KeyModifiers::CONTROL), b"\x1b[3;5~");
        assert_eq!(enc(KeyCode::PageUp, KeyModifiers::SHIFT), b"\x1b[5;2~");
        assert_eq!(enc(KeyCode::F(1), KeyModifiers::SHIFT), b"\x1b[1;2P");
        assert_eq!(enc(KeyCode::F(5), KeyModifiers::CONTROL), b"\x1b[15;5~");
        assert_eq!(enc(KeyCode::Tab, KeyModifiers::CONTROL), b"\x1b[9;5u");
        assert_eq!(enc(KeyCode::Backspace, KeyModifiers::CONTROL), b"\x08");
        assert_eq!(enc(KeyCode::Char('/'), KeyModifiers::CONTROL), b"\x1f");
    }

    #[test]
    fn history_visual_mode_supports_char_line_motion_yank_and_two_step_escape() {
        use crate::selection::{HistoryCursorMove, SelectionMode};
        let mut router = InputRouter::default();
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        router.enter_history();
        assert_eq!(
            router.handle_key(key(KeyCode::Char('v'))),
            Action::HistoryVisual(Some(SelectionMode::Char))
        );
        assert_eq!(
            router.handle_key(key(KeyCode::Char('l'))),
            Action::HistoryCursor(HistoryCursorMove::Right)
        );
        assert_eq!(
            router.handle_key(key(KeyCode::Char('w'))),
            Action::HistoryCursor(HistoryCursorMove::WordForward)
        );
        assert_eq!(
            router.handle_key(key(KeyCode::Char('V'))),
            Action::HistoryVisual(Some(SelectionMode::Line))
        );
        // First Esc cancels visual mode while staying in History.
        assert_eq!(
            router.handle_key(key(KeyCode::Esc)),
            Action::HistoryVisual(None)
        );
        assert_eq!(router.focus, FocusMode::History);
        // Second Esc exits History to Pty.
        assert_eq!(router.handle_key(key(KeyCode::Esc)), Action::ExitHistory);
        assert_eq!(router.focus, FocusMode::Pty);

        // Enter visual mode again and yank with `y`.
        router.enter_history();
        assert_eq!(
            router.handle_key(key(KeyCode::Char('v'))),
            Action::HistoryVisual(Some(SelectionMode::Char))
        );
        assert_eq!(
            router.handle_key(key(KeyCode::Char('y'))),
            Action::HistoryYank
        );
        assert_eq!(router.focus, FocusMode::History);
    }
}
