//! Focus routing and configurable tmux-style prefix handling for the interactive TUI.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use poimen_config::KeymapConfig;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusMode {
    /// Keyboard input goes directly to the active shell (including `Ctrl+C`).
    Pty,
    /// Keyboard input navigates the session sidebar.
    Nav,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    None,
    PrefixChanged(bool),
    SendPty(Vec<u8>),
    FocusPty,
    FocusNav,
    SelectNext,
    SelectPrev,
    ToggleSidebar,
    NewSession,
    StopSession,
    SplitVertical,
    SplitHorizontal,
    NextPane,
    ToggleZoom,
    ReloadConfig,
    QuitDetach,
}

#[derive(Debug, Clone)]
pub struct InputRouter {
    pub focus: FocusMode,
    pub prefix_armed: bool,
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
            keymap,
        }
    }

    pub fn set_keymap(&mut self, keymap: KeymapConfig) {
        self.keymap = keymap;
        self.prefix_armed = false;
    }

    pub fn keymap(&self) -> &KeymapConfig {
        &self.keymap
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> Action {
        if key.kind == KeyEventKind::Release {
            return Action::None;
        }
        match self.focus {
            FocusMode::Pty => self.handle_pty_key(key),
            FocusMode::Nav => self.handle_nav_key(key),
        }
    }

    fn matches_prefix(&self, key: KeyEvent) -> bool {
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
                KeyCode::Char('q') => Action::QuitDetach,
                _ => Action::PrefixChanged(false),
            };
        }

        if is_prefix {
            self.prefix_armed = true;
            return Action::PrefixChanged(true);
        }

        let bytes = encode_key_event(key);
        if bytes.is_empty() {
            Action::None
        } else {
            Action::SendPty(bytes)
        }
    }

    fn handle_nav_key(&mut self, key: KeyEvent) -> Action {
        self.prefix_armed = false;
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
        if matches_binding(key.code, &self.keymap.reload_config) {
            return Action::ReloadConfig;
        }
        if matches_binding(key.code, &self.keymap.detach) {
            return Action::QuitDetach;
        }
        match key.code {
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') | KeyCode::Esc | KeyCode::Tab => {
                self.focus = FocusMode::Pty;
                Action::FocusPty
            }
            KeyCode::Char('q') => Action::QuitDetach,
            _ => Action::None,
        }
    }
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

/// Encode a crossterm `KeyEvent` into VT/xterm input bytes for the PTY.
pub fn encode_key_event(key: KeyEvent) -> Vec<u8> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let mut out = Vec::new();
    match key.code {
        KeyCode::Char(c) => {
            if alt {
                out.push(0x1b);
            }
            if ctrl {
                if let Some(b) = ctrl_byte(c) {
                    out.push(b);
                }
            } else {
                let mut buf = [0u8; 4];
                out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            }
        }
        KeyCode::Enter => {
            if alt {
                out.push(0x1b);
            }
            out.push(b'\r');
        }
        KeyCode::Backspace => {
            if alt {
                out.push(0x1b);
            }
            out.push(0x7f);
        }
        KeyCode::Tab => out.push(b'\t'),
        KeyCode::BackTab => out.extend_from_slice(b"\x1b[Z"),
        KeyCode::Esc => out.push(0x1b),
        KeyCode::Up => out.extend_from_slice(b"\x1b[A"),
        KeyCode::Down => out.extend_from_slice(b"\x1b[B"),
        KeyCode::Right => out.extend_from_slice(b"\x1b[C"),
        KeyCode::Left => out.extend_from_slice(b"\x1b[D"),
        KeyCode::Home => out.extend_from_slice(b"\x1b[H"),
        KeyCode::End => out.extend_from_slice(b"\x1b[F"),
        KeyCode::Insert => out.extend_from_slice(b"\x1b[2~"),
        KeyCode::Delete => out.extend_from_slice(b"\x1b[3~"),
        KeyCode::PageUp => out.extend_from_slice(b"\x1b[5~"),
        KeyCode::PageDown => out.extend_from_slice(b"\x1b[6~"),
        KeyCode::F(n) => {
            let seq: &[u8] = match n {
                1 => b"\x1bOP",
                2 => b"\x1bOQ",
                3 => b"\x1bOR",
                4 => b"\x1bOS",
                5 => b"\x1b[15~",
                6 => b"\x1b[17~",
                7 => b"\x1b[18~",
                8 => b"\x1b[19~",
                9 => b"\x1b[20~",
                10 => b"\x1b[21~",
                11 => b"\x1b[23~",
                12 => b"\x1b[24~",
                _ => b"",
            };
            out.extend_from_slice(seq);
        }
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
        '_' => Some(0x1f),
        '?' => Some(0x7f),
        _ => None,
    }
}
