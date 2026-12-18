//! Focus routing and tmux-style `Ctrl-b` prefix handling for the interactive TUI.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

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
    QuitDetach,
}

#[derive(Debug, Clone)]
pub struct InputRouter {
    pub focus: FocusMode,
    pub prefix_armed: bool,
}

impl Default for InputRouter {
    fn default() -> Self {
        Self {
            focus: FocusMode::Pty,
            prefix_armed: false,
        }
    }
}

impl InputRouter {
    pub fn handle_key(&mut self, key: KeyEvent) -> Action {
        if key.kind == KeyEventKind::Release {
            return Action::None;
        }
        match self.focus {
            FocusMode::Pty => self.handle_pty_key(key),
            FocusMode::Nav => self.handle_nav_key(key),
        }
    }

    fn handle_pty_key(&mut self, key: KeyEvent) -> Action {
        let is_prefix = key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('b') | KeyCode::Char('B'));

        if self.prefix_armed {
            self.prefix_armed = false;
            if is_prefix {
                // `Ctrl-b Ctrl-b` forwards literal Ctrl-b (0x02) to the shell.
                return Action::SendPty(vec![0x02]);
            }
            return match key.code {
                KeyCode::Char('n') | KeyCode::Char('c') => Action::NewSession,
                KeyCode::Char('b') => Action::ToggleSidebar,
                KeyCode::Tab | KeyCode::Left | KeyCode::Char('h') => {
                    self.focus = FocusMode::Nav;
                    Action::FocusNav
                }
                KeyCode::Down | KeyCode::Char('j') => Action::SelectNext,
                KeyCode::Up | KeyCode::Char('k') | KeyCode::Char('p') => Action::SelectPrev,
                KeyCode::Char('x') => Action::StopSession,
                KeyCode::Char('d') | KeyCode::Char('q') => Action::QuitDetach,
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
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => Action::SelectPrev,
            KeyCode::Down | KeyCode::Char('j') => Action::SelectNext,
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') | KeyCode::Esc | KeyCode::Tab => {
                self.focus = FocusMode::Pty;
                Action::FocusPty
            }
            KeyCode::Char('n') | KeyCode::Char('c') => Action::NewSession,
            KeyCode::Char('b') => Action::ToggleSidebar,
            KeyCode::Char('x') => Action::StopSession,
            KeyCode::Char('q') | KeyCode::Char('d') => Action::QuitDetach,
            _ => Action::None,
        }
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
