//! A terminal on another machine of the network, shown in the TUI (`poimen mesh terminal`, inside).
//!
//! The bytes the other machine's terminal prints are fed to a terminal emulator here, and its
//! screen is drawn like any pane's. Nothing about the network is linked in: the stream comes from
//! the network helper through a local socket (`poimen_daemon::terminal_client`).
use poimen_daemon::terminal_client::{Opened, Remote};
use poimen_protocol::holder::{ScreenColor, ScreenRow, ScreenRun, ScreenSnapshot};
use poimen_protocol::read_frame;
use poimen_protocol::terminal::{CloseReason, FromHost, Mode};
use poimen_vt::{Color, Screen};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;

/// Lines of history the emulator keeps for a remote terminal. Small: it is a window, not a log.
const SCROLLBACK: usize = 200;

fn color(c: Color) -> ScreenColor {
    match c {
        Color::Default => ScreenColor::Default,
        Color::Indexed(index) => ScreenColor::Indexed { index },
        Color::Rgb(r, g, b) => ScreenColor::Rgb { r, g, b },
    }
}

/// The emulator's screen in the form the panes are drawn from.
fn snapshot(screen: &Screen) -> ScreenSnapshot {
    let snap = screen.snapshot();
    ScreenSnapshot {
        seq: snap.seq,
        output_offset: 0,
        rows: snap.rows,
        cols: snap.cols,
        cursor_row: snap.cursor_row,
        cursor_col: snap.cursor_col,
        cursor_visible: snap.cursor_visible,
        alt_screen: snap.alt_screen,
        mouse_reporting: false,
        mouse_sgr: false,
        lines: snap
            .lines
            .iter()
            .map(|row| ScreenRow {
                runs: row
                    .runs
                    .iter()
                    .map(|r| ScreenRun {
                        text: r.text.clone(),
                        fg: color(r.style.fg),
                        bg: color(r.style.bg),
                        flags: r.style.flags,
                    })
                    .collect(),
            })
            .collect(),
    }
}

/// What the reading thread leaves for the draw loop.
struct Shared {
    screen: Mutex<Screen>,
    /// The screen changed since the draw loop last took it.
    dirty: AtomicBool,
    ended: Mutex<Option<String>>,
}

pub struct RemoteTerm {
    remote: Remote,
    shared: Arc<Shared>,
    /// The first twelve characters of the other machine's id, for the title.
    pub peer: String,
    pub target: String,
    pub opened: Opened,
    size: (u16, u16),
}

/// What closing a stream is called, in words.
pub fn close_text(reason: Option<CloseReason>) -> &'static str {
    match reason {
        Some(CloseReason::Exited) => "the program in that terminal ended",
        Some(CloseReason::AccessRevoked) => "that machine took your access to terminals back",
        Some(CloseReason::WriteRevoked) => {
            "that machine took back your right to type; open it again to watch"
        }
        Some(CloseReason::HostStopping) => "that machine stopped serving the terminal",
        Some(CloseReason::Requested) => "closed",
        Some(CloseReason::Violation) => "the other machine ended the terminal (protocol error)",
        None => "the connection to that machine ended",
    }
}

/// Open the terminal in the background; the receiver gets the result once. Dialing a machine can
/// take seconds, and the TUI must keep drawing meanwhile.
pub fn start(
    door: String,
    ticket: String,
    peer: String,
    target: String,
    write: bool,
    cols: u16,
    rows: u16,
) -> Receiver<Result<RemoteTerm, String>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mode = if write { Mode::Write } else { Mode::Observe };
        let result = Remote::connect(&door, &ticket, &target, mode, cols, rows).map(
            |(remote, opened, mut reader)| {
                let shared = Arc::new(Shared {
                    screen: Mutex::new(Screen::new(opened.rows, opened.cols, SCROLLBACK)),
                    dirty: AtomicBool::new(true),
                    ended: Mutex::new(None),
                });
                let feed = shared.clone();
                thread::spawn(move || {
                    let why = loop {
                        match read_frame::<_, FromHost>(&mut reader) {
                            Ok(FromHost::Output { data }) => {
                                feed.screen
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .feed(&data);
                                feed.dirty.store(true, Ordering::SeqCst);
                            }
                            Ok(FromHost::Closed { reason }) => break Some(reason),
                            Ok(_) => {}
                            Err(_) => break None,
                        }
                    };
                    *feed.ended.lock().unwrap_or_else(|e| e.into_inner()) =
                        Some(close_text(why).to_string());
                    feed.dirty.store(true, Ordering::SeqCst);
                });
                RemoteTerm {
                    remote,
                    shared,
                    peer: peer.chars().take(12).collect(),
                    target,
                    size: (opened.cols, opened.rows),
                    opened,
                }
            },
        );
        let _ = tx.send(result);
    });
    rx
}

impl RemoteTerm {
    pub fn writable(&self) -> bool {
        self.opened.mode == Mode::Write
    }

    /// The screen, if it changed since the last call.
    pub fn take_screen(&self) -> Option<ScreenSnapshot> {
        if !self.shared.dirty.swap(false, Ordering::SeqCst) {
            return None;
        }
        Some(snapshot(
            &self.shared.screen.lock().unwrap_or_else(|e| e.into_inner()),
        ))
    }

    /// Why the stream ended, once it has.
    pub fn ended(&self) -> Option<String> {
        self.shared
            .ended
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Send keys. A watcher sends none: the other machine would end the stream.
    pub fn input(&mut self, bytes: &[u8]) {
        if self.writable() && !bytes.is_empty() {
            let _ = self.remote.input(bytes);
        }
    }

    /// Make the terminal fit the window, but only when we may: a watcher never reshapes it.
    pub fn fit(&mut self, cols: u16, rows: u16) {
        if !self.writable() || cols == 0 || rows == 0 || self.size == (cols, rows) {
            return;
        }
        self.size = (cols, rows);
        let _ = self.remote.resize(cols, rows);
        self.shared
            .screen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .resize(rows, cols);
        self.shared.dirty.store(true, Ordering::SeqCst);
    }

    pub fn close(&mut self) {
        self.remote.close();
    }
}

impl Drop for RemoteTerm {
    fn drop(&mut self) {
        self.remote.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_emulated_screen_reaches_the_pane_form_with_styles_and_cursor() {
        let mut screen = Screen::new(5, 20, 10);
        screen.feed(b"hello \x1b[1;31mred\x1b[0m\r\nline2");
        let snap = snapshot(&screen);
        assert_eq!((snap.rows, snap.cols), (5, 20));
        let first: String = snap.lines[0].runs.iter().map(|r| r.text.as_str()).collect();
        assert!(first.starts_with("hello red"), "{first:?}");
        let red = snap.lines[0]
            .runs
            .iter()
            .find(|r| r.text.contains("red"))
            .unwrap();
        assert_ne!(red.fg, ScreenColor::Default);
        assert_ne!(red.flags, 0, "bold was lost");
        assert_eq!((snap.cursor_row, snap.cursor_col), (1, 5));
    }
}
