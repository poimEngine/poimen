//! The screen of a TUI that runs in a real terminal.
use std::sync::mpsc;
use std::time::{Duration, Instant};

pub struct MiniVtScreen(poimen_vt::Screen);

impl MiniVtScreen {
    pub fn new(rows: u16, cols: u16) -> Self {
        Self(poimen_vt::Screen::new(rows, cols, 0))
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        self.0.feed(bytes);
    }

    pub fn text(&self) -> String {
        self.0.snapshot().plain_lines().join("\n")
    }
}

#[test]
fn pty_read_boundaries_do_not_change_the_visible_frame() {
    let output = "stale status\x1b[1;1H\x1b[2Kclosed workspace w1 · listo".as_bytes();
    let mut screen = MiniVtScreen::new(2, 40);
    for byte in output {
        screen.feed(std::slice::from_ref(byte));
    }
    assert_eq!(screen.text().trim(), "closed workspace w1 · listo");
}

pub fn wait_screen_contains(rx: &mpsc::Receiver<Vec<u8>>, screen: &mut MiniVtScreen, needle: &str) {
    let deadline = Instant::now() + Duration::from_secs(12);
    while !screen.text().contains(needle) {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(bytes) => screen.feed(&bytes),
            Err(_) => panic!(
                "timed out waiting for {needle:?} on rendered TUI screen:\n{}",
                screen.text()
            ),
        }
    }
}

#[allow(dead_code)]
pub fn wait_screen_without(rx: &mpsc::Receiver<Vec<u8>>, screen: &mut MiniVtScreen, needle: &str) {
    let deadline = Instant::now() + Duration::from_secs(12);
    while screen.text().contains(needle) {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(bytes) => screen.feed(&bytes),
            Err(_) => panic!(
                "timed out waiting for {needle:?} to disappear from rendered TUI screen:\n{}",
                screen.text()
            ),
        }
    }
}
