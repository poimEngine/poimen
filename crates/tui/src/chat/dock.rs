//! Unified workspace shell + `:chat` split host built on [`PaneLayout`] (#644).
//!
//! Shell and `:chat` panes live in the same binary split tree so `Ctrl-b o` (next pane),
//! `Ctrl-b z` (zoom), `Ctrl-b < > + - =` (resize/equalize), and border drag work uniformly
//! across PTY panes and `:chat` threads while preserving drafts, reading spots, and holder
//! lifetimes.
use super::{After, Chat, Draft, Mode, ThreadAccount, Transfer, Uuid, same_account};
use crate::layout::{LayoutMetrics, ViewState, accent, render_within};
use crate::split::{PaneLayout, SplitAxis};
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind};
use poimen_domain::topology::WorkspaceId;
use ratatui::{
    Frame,
    layout::{Position, Rect},
    widgets::Paragraph,
};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// Leaf of the unified workspace dock split tree: either the PTY shell area or a `:chat` slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum DockPane {
    Shell,
    Chat(usize),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DockEvent {
    Shell,
    Consumed,
    Accounts,
    Navigation,
    Copy(String),
}

pub(crate) struct ChatDock {
    socket: PathBuf,
    host: String,
    chats: Vec<Chat>,
    layout: PaneLayout<DockPane>,
    detached: Vec<DockPane>,
    regions: Vec<(DockPane, Rect)>,
    last_area: Rect,
}

impl ChatDock {
    pub(crate) fn new(socket: PathBuf, host: String) -> Self {
        Self {
            socket,
            host,
            chats: Vec::new(),
            layout: PaneLayout::single(DockPane::Shell),
            detached: Vec::new(),
            regions: Vec::new(),
            last_area: Rect::default(),
        }
    }

    pub(crate) fn has_shell(&self) -> bool {
        self.layout.contains(DockPane::Shell)
    }

    pub(crate) fn focused(&self) -> bool {
        matches!(self.layout.focused(), Some(DockPane::Chat(_)))
    }

    pub(crate) fn has_multiple_panes(&self) -> bool {
        self.layout.pane_count() > 1
    }

    pub(crate) fn active_thread(&self) -> bool {
        matches!(
            self.layout.focused(),
            Some(DockPane::Chat(i)) if self.chats.get(i).is_some_and(|c| c.talk.is_some())
        )
    }

    pub(crate) fn clipboard_note(&mut self, message: String) {
        if let Some(DockPane::Chat(i)) = self.layout.focused()
            && let Some(chat) = self.chats.get_mut(i)
        {
            chat.clipboard_note(message);
        }
    }

    /// Cycle focus to the next visible pane in the unified Shell + `:chat` split tree (`Ctrl-b o`).
    pub(crate) fn next_pane(&mut self) -> bool {
        if self.layout.pane_count() <= 1 {
            return false;
        }
        self.layout.focus_next_pane().is_some()
    }

    /// Toggle zoom on the focused Shell or `:chat` pane (`Ctrl-b z`).
    pub(crate) fn toggle_zoom(&mut self) -> bool {
        self.layout.toggle_zoom()
    }

    /// Resize the focused Shell or `:chat` pane along `axis` (`Ctrl-b < > + -`).
    pub(crate) fn resize_focused(&mut self, axis: SplitAxis, grow: bool) -> bool {
        self.layout.resize_focused(axis, grow)
    }

    /// Reset all Shell / `:chat` split ratios back to 50/50 (`Ctrl-b =`).
    pub(crate) fn equalize(&mut self) {
        self.layout.equalize();
    }

    /// Locate a draggable split separator between Shell and `:chat` panes at `(col, row)`.
    pub(crate) fn border_at(&self, col: u16, row: u16) -> Option<Vec<bool>> {
        if self.last_area.width == 0
            || usize::from(self.last_area.width) / self.layout.pane_count().max(1) < 48
        {
            return None;
        }
        self.layout.border_at(self.last_area, col, row)
    }

    /// Drag a Shell / `:chat` split separator to `(col, row)`.
    pub(crate) fn drag_border(&mut self, path: &[bool], col: u16, row: u16) {
        self.layout.drag_border(path, self.last_area, col, row);
    }

    pub(crate) fn focus_shell(&mut self) {
        self.show(DockPane::Shell);
    }

    pub(crate) fn shell_visible(&self) -> bool {
        self.regions.iter().any(|(p, _)| *p == DockPane::Shell)
    }

    pub(crate) fn browse(
        &mut self,
        workspace: String,
        cwd: PathBuf,
        config: &poimen_config::Config,
        account: Option<ThreadAccount>,
    ) {
        let slot = self.chats.iter().position(|chat| {
            chat.workspace == workspace
                && chat.talk.is_none()
                && chat.transfer.is_none()
                && chat.creating.is_none()
                && chat.account.as_ref().map(|a| &a.id) == account.as_ref().map(|a| &a.id)
        });
        if let Some(i) = slot {
            self.show(DockPane::Chat(i));
            return;
        }
        let mut chat = Chat::new(&self.socket);
        chat.host = self.host.clone();
        chat.account = account;
        chat.open(workspace, cwd, config);
        self.push(chat);
    }

    /// Show `thread` in the focused conversation, or where it is already open.
    pub(crate) fn enter(&mut self, thread: Uuid) {
        if let Some(existing) = self
            .chats
            .iter()
            .position(|c| c.talk.as_ref().is_some_and(|t| t.thread == thread))
        {
            self.show(DockPane::Chat(existing));
            return;
        }
        if let Some(DockPane::Chat(i)) = self.layout.focused() {
            self.chats[i].enter(thread, Mode::Read);
        }
    }

    /// Focus an already-tracked `:chat` thread, returning `true` if found.
    pub(crate) fn focus_thread(&mut self, thread: Uuid) -> bool {
        if let Some(existing) = self
            .chats
            .iter()
            .position(|c| c.talk.as_ref().is_some_and(|t| t.thread == thread))
        {
            self.show(DockPane::Chat(existing));
            return true;
        }
        if let Some(picker) = self.chats.iter().position(|c| {
            c.threads
                .as_ref()
                .is_some_and(|all| all.iter().any(|t| t.thread == thread))
        }) {
            self.show(DockPane::Chat(picker));
            self.chats[picker].enter(thread, Mode::Read);
            return true;
        }
        false
    }

    fn push(&mut self, chat: Chat) {
        let idx = self.chats.len();
        self.chats.push(chat);
        let pane = DockPane::Chat(idx);
        if self.layout.pane_count() == 0 {
            self.layout = PaneLayout::single(pane);
        } else {
            self.layout.split_focused(SplitAxis::Vertical, pane);
        }
    }

    fn companion(&self, i: usize) -> Chat {
        let source = &self.chats[i];
        let mut chat = Chat::new(&self.socket);
        chat.host = self.host.clone();
        chat.workspace = source.workspace.clone();
        chat.cwd = source.cwd.clone();
        chat.vendors = source.vendors.clone();
        chat.open = true;
        chat
    }

    fn existing_thread(&self, workspace: &str, thread: Uuid, except: usize) -> Option<usize> {
        self.chats.iter().enumerate().position(|(i, c)| {
            i != except
                && c.workspace == workspace
                && c.talk.as_ref().is_some_and(|t| t.thread == thread)
        })
    }

    pub(crate) fn transfer(&mut self, account: ThreadAccount) -> Result<(), &'static str> {
        let Some(DockPane::Chat(i)) = self.layout.focused() else {
            return Err("Focus a source conversation first.");
        };
        let source = &self.chats[i];
        let info = source
            .talk
            .as_ref()
            .and_then(|t| t.info.as_ref())
            .ok_or("Open the source thread first.")?;
        if same_account(Some(&account), info.account.as_ref()) {
            return Err("This thread already belongs to that account.");
        }
        let mut chat = self.companion(i);
        chat.account = Some(account.clone());
        chat.transfer = Some(Transfer {
            source: info.clone(),
            account,
            summary: Draft::default(),
            id: Uuid::now_v7(),
        });
        self.push(chat);
        Ok(())
    }

    pub(crate) fn export_persisted(&self) -> Vec<crate::persistence::PersistedChatWorkspace> {
        let shell_hidden = !self.has_shell();
        let focused = self.layout.focused();
        self.chats
            .iter()
            .enumerate()
            .filter(|(_, chat)| chat.open)
            .filter_map(|(i, chat)| {
                chat.export_persisted(shell_hidden, focused == Some(DockPane::Chat(i)))
            })
            .collect()
    }

    pub(crate) fn restore_persisted(
        &mut self,
        saved: &crate::persistence::PersistedChatWorkspace,
        cwd: PathBuf,
        config: &poimen_config::Config,
    ) {
        self.browse(saved.workspace.clone(), cwd, config, None);
        if let Some(DockPane::Chat(i)) = self.layout.focused() {
            self.chats[i].restore_persisted(
                saved.active_thread,
                &saved.presentation,
                saved.spots.clone(),
                saved.drafts.clone(),
            );
            if saved.shell_hidden {
                self.layout.remove_target(DockPane::Shell);
                if !self.detached.contains(&DockPane::Shell) {
                    self.detached.push(DockPane::Shell);
                }
            } else if !saved.focused_chat {
                self.layout.focus_target(DockPane::Shell);
            }
        }
    }

    pub(crate) fn pending_attention_items(&self) -> Vec<crate::attention::ChatAttentionSignal> {
        self.chats
            .iter()
            .flat_map(Chat::pending_attention_items)
            .collect()
    }

    /// Unified `:chat` thread summaries across every slot in this dock for `Workspaces`/`Agents` (#644).
    pub(crate) fn thread_summaries(
        &self,
        workspace: Option<WorkspaceId>,
    ) -> Vec<crate::workspace_tree::ChatThreadSummary> {
        let focused = self.layout.focused();
        let mut merged: BTreeMap<Uuid, crate::workspace_tree::ChatThreadSummary> = BTreeMap::new();
        for (idx, chat) in self.chats.iter().enumerate() {
            let is_focused = focused == Some(DockPane::Chat(idx));
            for summary in chat.thread_summaries(workspace, is_focused) {
                match merged.get_mut(&summary.thread) {
                    Some(existing) => {
                        existing.is_focused |= summary.is_focused;
                        if summary.pending_requests > existing.pending_requests
                            || summary.activity < existing.activity
                        {
                            existing.activity = summary.activity;
                            existing.pending_requests = summary.pending_requests;
                        }
                        if existing.provider.is_none() {
                            existing.provider = summary.provider;
                        }
                    }
                    None => {
                        merged.insert(summary.thread, summary);
                    }
                }
            }
        }
        merged.into_values().collect()
    }

    pub(crate) fn tick(&mut self) -> bool {
        let mut changed = false;
        for chat in &mut self.chats {
            changed |= chat.tick() && chat.open;
        }
        changed
    }

    fn show(&mut self, pane: DockPane) {
        if let DockPane::Chat(i) = pane
            && let Some(chat) = self.chats.get_mut(i)
            && !chat.open
        {
            chat.open = true;
            if let Some(talk) = &mut chat.talk {
                // Refresh ownership and turn state before allowing another send.
                talk.info = None;
            } else {
                chat.threads = None;
                chat.selected = None;
            }
            chat.watch();
        }
        self.detached.retain(|id| *id != pane);
        if self.layout.contains(pane) {
            self.layout.focus_target(pane);
        } else if self.layout.pane_count() == 0 {
            self.layout = PaneLayout::single(pane);
        } else {
            self.layout.split_focused(SplitAxis::Vertical, pane);
        }
    }

    pub(crate) fn detach_focused(&mut self) {
        let Some(pane) = self.layout.focused() else {
            return;
        };
        if pane == DockPane::Shell && self.layout.pane_count() <= 1 {
            return;
        }
        if let DockPane::Chat(i) = pane
            && let Some(chat) = self.chats.get_mut(i)
        {
            chat.open = false;
            chat.link.rest();
        }
        self.layout.remove_target(pane);
        self.detached.retain(|id| *id != pane);
        self.detached.push(pane);
        if self.layout.pane_count() == 0 {
            self.show(DockPane::Shell);
        }
    }

    pub(crate) fn reopen_last(&mut self) {
        if let Some(pane) = self.detached.pop() {
            self.show(pane);
        }
    }

    pub(crate) fn draw(&mut self, frame: &mut Frame<'_>, state: &ViewState) -> LayoutMetrics {
        let area = frame.area();
        self.last_area = area;
        let count = self.layout.pane_count();
        let rects = if count > 1 && usize::from(area.width) / count < 48 {
            self.layout
                .focused()
                .map(|p| vec![(p, area)])
                .unwrap_or_default()
        } else {
            self.layout.visible_rects(area)
        };
        let focused_pane = self.layout.focused();
        let zoomed = self.layout.is_zoomed();
        let mut metrics = LayoutMetrics::default();
        self.regions.clear();
        for (pane, pane_area) in rects {
            self.regions.push((pane, pane_area));
            let focused = Some(pane) == focused_pane;
            let mut body = pane_area;
            body.height = body.height.saturating_sub(1);
            match pane {
                DockPane::Chat(i) => {
                    let area = crate::layout::tool_area_within(
                        frame,
                        body,
                        state,
                        self.chats[i].talk.is_some(),
                    );
                    super::draw(
                        frame,
                        area,
                        &mut self.chats[i],
                        state.effective_ascii(),
                        accent(state),
                        focused,
                    );
                }
                DockPane::Shell => {
                    metrics = render_within(frame, body, state, focused);
                }
            }
            if pane_area.height > 0 {
                let name = match pane {
                    DockPane::Chat(_) => format!("Chat@{}", super::text::line(&self.host)),
                    DockPane::Shell => "Shell".into(),
                };
                let mark = if focused { ">" } else { " " };
                let zoom_tag = if focused && zoomed { " [ZOOM]" } else { "" };
                let hint =
                    format!("{mark}{name}{zoom_tag}  Ctrl-b o pane  z zoom  </> resize  :accounts");
                frame.render_widget(
                    Paragraph::new(hint),
                    Rect::new(pane_area.x, body.bottom(), pane_area.width, 1),
                );
            }
        }
        metrics
    }

    pub(crate) fn event(&mut self, event: &Event, mouse_enabled: bool) -> DockEvent {
        // Legacy F6–F9 aliases delegate to the unified PaneLayout operations so existing workflows
        // keep working alongside the canonical `Ctrl-b o/z/</>/=` & `:accounts` commands.
        if let Event::Key(key) = event
            && key.modifiers == KeyModifiers::NONE
            && matches!(key.code, KeyCode::F(6..=9))
        {
            if key.kind == KeyEventKind::Press {
                match key.code {
                    KeyCode::F(6) => {
                        self.next_pane();
                    }
                    KeyCode::F(7) => self.detach_focused(),
                    KeyCode::F(8) => self.reopen_last(),
                    KeyCode::F(9) => return DockEvent::Accounts,
                    _ => unreachable!(),
                }
            }
            return DockEvent::Consumed;
        }
        if let Event::Mouse(mouse) = event {
            if !mouse_enabled {
                return DockEvent::Consumed;
            }
            let over = self
                .regions
                .iter()
                .find(|(_, r)| r.contains(Position::new(mouse.column, mouse.row)));
            if let Some(&(pane, _)) = over
                && self.layout.focused() != Some(pane)
            {
                if mouse.kind == MouseEventKind::Down(MouseButton::Left) {
                    self.layout.focus_target(pane);
                    if pane == DockPane::Shell {
                        return DockEvent::Shell;
                    }
                }
                return DockEvent::Consumed;
            }
        }
        let Some(DockPane::Chat(i)) = self.layout.focused() else {
            return DockEvent::Shell;
        };
        let was_picker = self.chats[i].talk.is_none() && self.chats[i].transfer.is_none();
        match self.chats[i].event(event) {
            After::Stay => {
                // Selecting an attached or detached thread returns to its existing
                // composer, scroll and event stream, including unsent edits.
                if was_picker
                    && let Some(thread) = self.chats[i].talk.as_ref().map(|t| t.thread)
                    && let Some(existing) =
                        self.existing_thread(&self.chats[i].workspace, thread, i)
                    && self.chats[i]
                        .threads
                        .as_ref()
                        .and_then(|all| all.iter().find(|t| t.thread == thread))
                        .is_some_and(|info| self.chats[existing].accepts(info))
                {
                    self.chats[i].talk = None;
                    self.chats[i].link.rest();
                    self.chats[i].open = false;
                    self.layout.remove_target(DockPane::Chat(i));
                    self.show(DockPane::Chat(existing));
                }
            }
            After::Copy(text) => return DockEvent::Copy(text),
            After::Source(thread) => {
                if let Some(existing) = self.existing_thread(&self.chats[i].workspace, thread, i) {
                    self.show(DockPane::Chat(existing));
                } else {
                    let mut chat = self.companion(i);
                    chat.enter(thread, Mode::Read);
                    self.push(chat);
                }
            }
            After::CancelTransfer(source) => {
                let source = self.existing_thread(&self.chats[i].workspace, source, i);
                self.chats.remove(i);
                self.layout.remove_target(DockPane::Chat(i));
                self.layout.remap(|p| match p {
                    DockPane::Chat(slot) if slot > i => DockPane::Chat(slot - 1),
                    other => other,
                });
                for slot in &mut self.detached {
                    if let DockPane::Chat(idx) = slot
                        && *idx > i
                    {
                        *idx -= 1;
                    }
                }
                self.regions.clear();
                let next = source.map_or(DockPane::Shell, |slot| {
                    DockPane::Chat(if slot > i { slot - 1 } else { slot })
                });
                self.show(next);
            }
            After::Terminal => self.detach_focused(),
            After::Navigation => {
                self.detach_focused();
                self.show(DockPane::Shell);
                return DockEvent::Navigation;
            }
        }
        DockEvent::Consumed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::Mode;
    use crossterm::event::KeyEvent;

    #[test]
    fn independent_composers_keep_scroll_and_event_cursor_through_detach() {
        let socket = PathBuf::from("/nonexistent/poimen-test.sock");
        let mut dock = ChatDock::new(socket.clone(), "fixture".into());
        let ids = [Uuid::now_v7(), Uuid::now_v7()];
        for thread in ids {
            let mut chat = Chat::new(&socket);
            chat.workspace = "w1".into();
            chat.open = true;
            chat.enter(thread, Mode::Read);
            dock.push(chat);
        }
        let key = |dock: &mut ChatDock, code| dock.event(&Event::Key(KeyEvent::from(code)), false);
        key(&mut dock, KeyCode::Char('g'));
        key(&mut dock, KeyCode::Char('i'));
        dock.event(&Event::Paste("second draft".into()), false);
        let (tx, rx) = std::sync::mpsc::channel();
        dock.chats[1].link.orders = tx;
        dock.chats[1].talk.as_mut().unwrap().seen = Some(7);
        key(&mut dock, KeyCode::F(7));
        assert_eq!(key(&mut dock, KeyCode::Char('s')), DockEvent::Shell);
        key(&mut dock, KeyCode::F(6));
        key(&mut dock, KeyCode::Char('i'));
        dock.event(&Event::Paste("first draft".into()), false);
        key(&mut dock, KeyCode::F(8));
        assert_eq!(dock.layout.focused(), Some(DockPane::Chat(1)));
        let talk = dock.chats[1].talk.as_ref().unwrap();
        assert_eq!(
            (talk.thread, talk.spot, talk.seen),
            (ids[1], Some((0, 0)), Some(7))
        );
        assert_eq!(dock.chats[0].drafts[&ids[0]].text, "first draft");
        assert_eq!(dock.chats[0].talk.as_ref().unwrap().spot, None);
        assert_eq!(dock.chats[1].drafts[&ids[1]].text, "second draft");
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn unified_pane_layout_supports_resize_zoom_next_pane_and_thread_summaries() {
        let socket = PathBuf::from("/nonexistent/poimen-test.sock");
        let mut dock = ChatDock::new(socket.clone(), "fixture".into());
        let tid = Uuid::now_v7();
        let mut chat = Chat::new(&socket);
        chat.workspace = "w1".into();
        chat.open = true;
        chat.enter(tid, Mode::Read);
        if let Some(talk) = chat.talk.as_mut() {
            talk.vendor = Some("Anthropic".into());
            talk.requests
                .push(poimen_protocol::v2::threads::ThreadRequest {
                    thread: tid,
                    request: Uuid::now_v7(),
                    place: 1,
                    turn: Uuid::now_v7(),
                    item: "req-1".into(),
                    asked_at_ms: 1,
                    state: "pending".into(),
                    ask: poimen_protocol::v2::threads::Ask::Question {
                        message: "Continue?".into(),
                        schema: serde_json::Value::Null,
                    },
                    decision: None,
                });
        }
        dock.push(chat);

        // Unified split holds Shell + Chat(0) and supports resize/zoom/focus cycling.
        assert!(dock.has_multiple_panes());
        assert!(dock.focused());
        assert!(dock.resize_focused(SplitAxis::Vertical, true));
        assert!(dock.toggle_zoom());
        assert!(dock.next_pane());
        assert!(!dock.focused()); // Back on Shell

        // Waiting `:chat` thread is surfaced for Workspaces & Agents even while Shell is focused.
        let summaries = dock.thread_summaries(Some(WorkspaceId::new(1)));
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].thread, tid);
        assert_eq!(
            summaries[0].activity,
            crate::activity::AgentActivity::Waiting
        );
        assert_eq!(summaries[0].pending_requests, 1);
        assert!(!summaries[0].is_focused);

        // Focusing the thread from Workspaces/Agents switches focus back to the chat pane.
        assert!(dock.focus_thread(tid));
        assert!(dock.focused());
    }
}
