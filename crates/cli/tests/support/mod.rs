//! The screen of a TUI that runs in a real terminal.
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Minimal VT100/xterm screen grid for E2E assertions on real ratatui PTY output,
/// immune to ratatui's differential cursor-jump optimizations (`CSI row;col H`, `CSI n C`, `CSI K`, `CSI J`).
pub struct MiniVtScreen {
    rows: usize,
    cols: usize,
    grid: Vec<Vec<char>>,
    r: usize,
    c: usize,
    buf: Vec<u8>,
}

impl MiniVtScreen {
    pub fn new(rows: usize, cols: usize) -> Self {
        Self {
            rows,
            cols,
            grid: vec![vec![' '; cols]; rows],
            r: 0,
            c: 0,
            buf: Vec::new(),
        }
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
        let text = String::from_utf8_lossy(&self.buf).into_owned();
        self.buf.clear();
        let chars: Vec<char> = text.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            match chars[i] {
                '\x1b' => {
                    if i + 1 >= chars.len() {
                        break;
                    }
                    match chars[i + 1] {
                        '[' => {
                            let mut j = i + 2;
                            while j < chars.len() && !('@'..='~').contains(&chars[j]) {
                                j += 1;
                            }
                            if j >= chars.len() {
                                break;
                            }
                            let params: String = chars[i + 2..j].iter().collect();
                            let cmd = chars[j];
                            self.apply_csi(&params, cmd);
                            i = j + 1;
                        }
                        ']' => {
                            let mut j = i + 2;
                            while j < chars.len() && chars[j] != '\x07' {
                                if chars[j] == '\x1b' && j + 1 < chars.len() && chars[j + 1] == '\\'
                                {
                                    j += 1;
                                    break;
                                }
                                j += 1;
                            }
                            i = (j + 1).min(chars.len());
                        }
                        _ => i += 2,
                    }
                }
                '\r' => {
                    self.c = 0;
                    i += 1;
                }
                '\n' => {
                    if self.r + 1 < self.rows {
                        self.r += 1;
                    }
                    i += 1;
                }
                '\x08' => {
                    self.c = self.c.saturating_sub(1);
                    i += 1;
                }
                ch if !ch.is_control() => {
                    if self.r < self.rows && self.c < self.cols {
                        self.grid[self.r][self.c] = ch;
                    }
                    if self.c + 1 < self.cols {
                        self.c += 1;
                    }
                    i += 1;
                }
                _ => i += 1,
            }
        }
    }

    fn apply_csi(&mut self, params: &str, cmd: char) {
        let clean = params.trim_start_matches(['?', '>', '!']);
        let nums: Vec<usize> = clean
            .split(';')
            .map(|p| p.parse::<usize>().unwrap_or(0))
            .collect();
        match cmd {
            'H' | 'f' => {
                let row = nums.first().copied().unwrap_or(1).max(1) - 1;
                let col = nums.get(1).copied().unwrap_or(1).max(1) - 1;
                self.r = row.min(self.rows - 1);
                self.c = col.min(self.cols - 1);
            }
            'A' => {
                let n = nums.first().copied().unwrap_or(1).max(1);
                self.r = self.r.saturating_sub(n);
            }
            'B' => {
                let n = nums.first().copied().unwrap_or(1).max(1);
                self.r = (self.r + n).min(self.rows - 1);
            }
            'C' => {
                let n = nums.first().copied().unwrap_or(1).max(1);
                self.c = (self.c + n).min(self.cols - 1);
            }
            'D' => {
                let n = nums.first().copied().unwrap_or(1).max(1);
                self.c = self.c.saturating_sub(n);
            }
            'G' => {
                let col = nums.first().copied().unwrap_or(1).max(1) - 1;
                self.c = col.min(self.cols - 1);
            }
            'K' => {
                let mode = nums.first().copied().unwrap_or(0);
                if self.r < self.rows {
                    match mode {
                        0 => {
                            for x in self.c..self.cols {
                                self.grid[self.r][x] = ' ';
                            }
                        }
                        1 => {
                            for x in 0..=self.c.min(self.cols - 1) {
                                self.grid[self.r][x] = ' ';
                            }
                        }
                        2 => {
                            for x in 0..self.cols {
                                self.grid[self.r][x] = ' ';
                            }
                        }
                        _ => {}
                    }
                }
            }
            'J' => {
                let mode = nums.first().copied().unwrap_or(0);
                if mode == 2 || mode == 3 {
                    for row in &mut self.grid {
                        row.fill(' ');
                    }
                }
            }
            _ => {}
        }
    }

    pub fn text(&self) -> String {
        self.grid
            .iter()
            .map(|row| row.iter().collect::<String>().trim_end().to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }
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
