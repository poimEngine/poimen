//! A workspace's chat views stay attached to one daemon socket. Hiding a view
//! changes presentation only. The shell tree and holder lifetime remain independent.
use super::{After, Chat, Draft, Mode, ThreadAccount, Transfer, Uuid, same_account};
use crate::layout::{LayoutMetrics, ViewState, accent, render_within};
use crate::split::companion_rects;
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind};
use ratatui::{
    Frame,
    layout::{Position, Rect},
    widgets::Paragraph,
};
use std::path::PathBuf;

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
    /// None addresses the shell layout.
    focus: Option<usize>,
    shell_hidden: bool,
    detached: Vec<Option<usize>>,
    regions: Vec<(Option<usize>, Rect)>,
}

impl ChatDock {
    pub(crate) fn new(socket: PathBuf, host: String) -> Self {
        Self {
            socket,
            host,
            chats: Vec::new(),
            focus: None,
            shell_hidden: false,
            detached: Vec::new(),
            regions: Vec::new(),
        }
    }

    pub(crate) fn has_shell(&self) -> bool {
        !self.shell_hidden
    }

    pub(crate) fn focused(&self) -> bool {
        self.focus.is_some()
    }

    pub(crate) fn active_thread(&self) -> bool {
        self.focus.is_some_and(|i| self.chats[i].talk.is_some())
    }

    pub(crate) fn clipboard_note(&mut self, message: String) {
        if let Some(i) = self.focus {
            self.chats[i].clipboard_note(message);
        }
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
            self.show(Some(i));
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
        let Some(i) = self.focus else {
            return;
        };
        match self.existing_thread(&self.chats[i].workspace, thread, i) {
            Some(existing) => self.show(Some(existing)),
            None => self.chats[i].enter(thread, Mode::Read),
        }
    }

    fn push(&mut self, chat: Chat) {
        self.focus = Some(self.chats.len());
        self.chats.push(chat);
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
        let i = self.focus.ok_or("Focus a source conversation first.")?;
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
        self.chats
            .iter()
            .enumerate()
            .filter(|(_, chat)| chat.open)
            .filter_map(|(i, chat)| chat.export_persisted(self.shell_hidden, self.focus == Some(i)))
            .collect()
    }

    pub(crate) fn restore_persisted(
        &mut self,
        saved: &crate::persistence::PersistedChatWorkspace,
        cwd: PathBuf,
        config: &poimen_config::Config,
    ) {
        self.browse(saved.workspace.clone(), cwd, config, None);
        if let Some(i) = self.focus {
            self.chats[i].restore_persisted(
                saved.active_thread,
                &saved.presentation,
                saved.spots.clone(),
                saved.drafts.clone(),
            );
            self.shell_hidden = saved.shell_hidden;
            if !saved.focused_chat && !self.shell_hidden {
                self.focus = None;
            }
        }
    }

    pub(crate) fn pending_attention_items(&self) -> Vec<crate::attention::ChatAttentionSignal> {
        self.chats
            .iter()
            .flat_map(Chat::pending_attention_items)
            .collect()
    }
    pub(crate) fn tick(&mut self) -> bool {
        let mut changed = false;
        for chat in &mut self.chats {
            changed |= chat.tick() && chat.open;
        }
        changed
    }

    fn visible(&self) -> Vec<Option<usize>> {
        (!self.shell_hidden)
            .then_some(None)
            .into_iter()
            .chain(
                self.chats
                    .iter()
                    .enumerate()
                    .filter(|(_, chat)| chat.open)
                    .map(|(i, _)| Some(i)),
            )
            .collect()
    }

    fn show(&mut self, pane: Option<usize>) {
        match pane {
            Some(i) => {
                let chat = &mut self.chats[i];
                if !chat.open {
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
            }
            None => self.shell_hidden = false,
        }
        self.detached.retain(|id| *id != pane);
        self.focus = pane;
    }

    fn detach(&mut self) {
        if self.focus.is_none() && self.visible().len() <= 1 {
            return;
        }
        let pane = self.focus;
        match pane {
            Some(i) => {
                let chat = &mut self.chats[i];
                chat.open = false;
                chat.link.rest();
            }
            None => self.shell_hidden = true,
        }
        self.detached.push(pane);
        if let Some(next) = self.visible().first() {
            self.focus = *next;
        } else {
            self.show(None);
        }
    }

    pub(crate) fn draw(&mut self, frame: &mut Frame<'_>, state: &ViewState) -> LayoutMetrics {
        let visible = self.visible();
        let index = visible.iter().position(|p| *p == self.focus).unwrap_or(0);
        let mut metrics = LayoutMetrics::default();
        self.regions.clear();
        for (n, area) in companion_rects(frame.area(), visible.len(), index) {
            let pane = visible[n];
            self.regions.push((pane, area));
            let focused = pane == self.focus;
            let mut body = area;
            body.height = body.height.saturating_sub(1);
            if let Some(i) = pane {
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
            } else {
                metrics = render_within(frame, body, state, focused);
            }
            if area.height > 0 {
                let name = match pane {
                    Some(_) => format!("Chat@{}", super::text::line(&self.host)),
                    None => "Shell".into(),
                };
                let mark = if focused { ">" } else { " " };
                let hint = format!("{mark}{name}  F6 focus  F7 detach  F8 reopen  F9 accounts");
                frame.render_widget(
                    Paragraph::new(hint),
                    Rect::new(area.x, body.bottom(), area.width, 1),
                );
            }
        }
        metrics
    }

    pub(crate) fn event(&mut self, event: &Event, mouse_enabled: bool) -> DockEvent {
        if let Event::Key(key) = event
            && key.modifiers == KeyModifiers::NONE
            && matches!(key.code, KeyCode::F(6..=9))
        {
            if key.kind == KeyEventKind::Press {
                match key.code {
                    KeyCode::F(6) => {
                        let visible = self.visible();
                        let at = visible.iter().position(|p| *p == self.focus).unwrap_or(0);
                        self.focus = visible[(at + 1) % visible.len()];
                    }
                    KeyCode::F(7) => self.detach(),
                    KeyCode::F(8) => {
                        if let Some(pane) = self.detached.pop() {
                            self.show(pane);
                        }
                    }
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
                && self.focus != pane
            {
                if mouse.kind == MouseEventKind::Down(MouseButton::Left) {
                    self.focus = pane;
                    if pane.is_none() {
                        return DockEvent::Shell;
                    }
                }
                return DockEvent::Consumed;
            }
        }
        let Some(i) = self.focus else {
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
                    self.show(Some(existing));
                }
            }
            After::Copy(text) => return DockEvent::Copy(text),
            After::Source(thread) => {
                if let Some(existing) = self.existing_thread(&self.chats[i].workspace, thread, i) {
                    self.show(Some(existing));
                } else {
                    let mut chat = self.companion(i);
                    chat.enter(thread, Mode::Read);
                    self.push(chat);
                }
            }
            After::CancelTransfer(source) => {
                let source = self.existing_thread(&self.chats[i].workspace, source, i);
                self.chats.remove(i);
                // Only hidden panes are saved here. The cancelled review was focused.
                for slot in self.detached.iter_mut().flatten() {
                    if *slot > i {
                        *slot -= 1;
                    }
                }
                self.regions.clear();
                self.show(source.map(|slot| if slot > i { slot - 1 } else { slot }));
            }
            After::Terminal => self.detach(),
            After::Navigation => {
                self.detach();
                self.show(None);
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
        assert_eq!(dock.focus, Some(1));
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
}
