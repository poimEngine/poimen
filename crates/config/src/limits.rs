//! Immutable per-session terminal limits, retention enforcement, paste checks, and key explanation (#21).

use crate::resolve::{Resolved, Source};
use crate::schema::Config;
use std::collections::VecDeque;

/// Maximum configurable `terminal.history_bytes` (64 MiB).
pub const MAX_HISTORY_BYTES: u64 = 64 * 1024 * 1024;

/// Immutable configuration snapshot captured when a session starts.
///
/// Later config reloads do not retroactively alter an existing session's snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalLimits {
    pub history_lines: u32,
    pub history_bytes: Option<u64>,
    pub max_paste_bytes: u32,
    pub confirm_multiline_paste: bool,
}

impl TerminalLimits {
    pub fn from_config(cfg: &Config) -> Self {
        Self {
            history_lines: cfg.terminal.scrollback_lines,
            history_bytes: cfg.terminal.history_bytes,
            max_paste_bytes: cfg.terminal.max_paste_bytes,
            confirm_multiline_paste: cfg.terminal.confirm_multiline_paste,
        }
    }

    pub fn check_paste(&self, data: &[u8]) -> PasteDecision {
        let len = data.len();
        let max = self.max_paste_bytes as usize;
        if len > max {
            return PasteDecision::TooLarge { len, max };
        }
        if self.confirm_multiline_paste && data.iter().any(|&b| b == b'\n' || b == b'\r') {
            let lines = data
                .split(|&b| b == b'\n')
                .filter(|part| !part.is_empty())
                .count()
                .max(1);
            return PasteDecision::NeedsConfirmation { lines };
        }
        PasteDecision::Allowed
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PasteDecision {
    Allowed,
    NeedsConfirmation { lines: usize },
    TooLarge { len: usize, max: usize },
}

/// Bounded scrollback retention enforcing both `history_lines` (including 0) and optional `history_bytes`.
#[derive(Debug, Clone)]
pub struct HistoryRetention {
    limits: TerminalLimits,
    lines: VecDeque<String>,
    total_bytes: u64,
}

impl HistoryRetention {
    pub fn new(limits: TerminalLimits) -> Self {
        Self {
            limits,
            lines: VecDeque::new(),
            total_bytes: 0,
        }
    }

    pub fn push_line(&mut self, line: String) {
        if self.limits.history_lines == 0 {
            return;
        }
        let line_bytes = line.len() as u64;
        if let Some(max_bytes) = self.limits.history_bytes
            && line_bytes > max_bytes
        {
            // A single line larger than the byte budget clears older lines and truncates safely on UTF-8 boundary.
            self.lines.clear();
            self.total_bytes = 0;
            let mut end = max_bytes as usize;
            while end > 0 && !line.is_char_boundary(end) {
                end -= 1;
            }
            if end > 0 {
                let truncated = line[..end].to_string();
                self.total_bytes = truncated.len() as u64;
                self.lines.push_back(truncated);
            }
            return;
        }

        self.lines.push_back(line);
        self.total_bytes += line_bytes;

        while self.lines.len() > self.limits.history_lines as usize {
            if let Some(old) = self.lines.pop_front() {
                self.total_bytes = self.total_bytes.saturating_sub(old.len() as u64);
            }
        }
        if let Some(max_bytes) = self.limits.history_bytes {
            while self.total_bytes > max_bytes && !self.lines.is_empty() {
                if let Some(old) = self.lines.pop_front() {
                    self.total_bytes = self.total_bytes.saturating_sub(old.len() as u64);
                }
            }
        }
    }

    pub fn len(&self) -> usize {
        self.lines.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    pub fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    pub fn lines(&self) -> impl Iterator<Item = &str> {
        self.lines.iter().map(String::as_str)
    }
}

/// Explain the effective value and winning source for one dotted configuration key.
pub fn explain_key<'a>(resolved: &'a Resolved, key: &str) -> Result<(String, &'a Source), String> {
    let c = &resolved.config;
    let src = |k: &str| resolved.sources.get(k).unwrap_or(&Source::Default);
    if let Some(value) = c.flow.value(key) {
        return Ok((value, src(key)));
    }
    match key {
        "validation" | "validation.mode" | "validation.workers" | "validation.max_concurrent" => {
            use crate::ValidationMode::*;
            let value = match (c.validation, key) {
                (Explicit(l), "validation.workers") => l.workers.to_string(),
                (Explicit(l), "validation.max_concurrent") => l.max_concurrent.to_string(),
                (Strict, "validation.workers" | "validation.max_concurrent") => "1".into(),
                (Adaptive, "validation.workers" | "validation.max_concurrent") => "policy".into(),
                (Explicit(l), "validation") => format!(
                    "explicit workers={} max_concurrent={}",
                    l.workers, l.max_concurrent
                ),
                (Explicit(_), _) => "explicit".into(),
                (Adaptive, _) => "adaptive".into(),
                (Strict, _) => "strict".into(),
            };
            Ok((value, src("validation")))
        }
        "session.default_shell_profile" => Ok((
            c.session
                .default_shell_profile
                .clone()
                .unwrap_or_else(|| "none".into()),
            src("session.default_shell_profile"),
        )),
        "session.max_concurrent" => Ok((
            c.session.max_concurrent.to_string(),
            src("session.max_concurrent"),
        )),
        "agents.default_provider" => Ok((
            c.agents
                .default_provider
                .clone()
                .unwrap_or_else(|| "none".into()),
            src("agents.default_provider"),
        )),
        "terminal.scrollback_lines" | "terminal.history_lines" => Ok((
            c.terminal.scrollback_lines.to_string(),
            src("terminal.scrollback_lines"),
        )),
        "terminal.history_bytes" => Ok((
            c.terminal
                .history_bytes
                .map(|b| b.to_string())
                .unwrap_or_else(|| "unlimited".into()),
            src("terminal.history_bytes"),
        )),
        "terminal.max_paste_bytes" => Ok((
            c.terminal.max_paste_bytes.to_string(),
            src("terminal.max_paste_bytes"),
        )),
        "terminal.confirm_multiline_paste" => Ok((
            c.terminal.confirm_multiline_paste.to_string(),
            src("terminal.confirm_multiline_paste"),
        )),
        "tui.sidebar_open" => Ok((c.tui.sidebar_open.to_string(), src("tui"))),
        "tui.sidebar_width" => Ok((
            c.tui
                .sidebar_width
                .map(|w| w.to_string())
                .unwrap_or_else(|| "auto".into()),
            src("tui"),
        )),
        "tui.border_style" => Ok((c.tui.border_style.as_str().to_string(), src("tui"))),
        "tui.ascii_only" => Ok((c.tui.ascii_only.to_string(), src("tui"))),
        "tui.mouse" => Ok((c.tui.mouse.to_string(), src("tui"))),
        "mesh.enabled" => Ok((c.mesh.enabled.to_string(), src("mesh"))),
        "mesh.relays" => Ok((c.mesh.relays.join(","), src("mesh"))),
        "mesh.allowed" => Ok((c.mesh.allowed.join(","), src("mesh"))),
        "mesh.ssh_port" => Ok((
            c.mesh.ssh_port.map(|p| p.to_string()).unwrap_or_default(),
            src("mesh"),
        )),
        "mesh.relay_ca" => Ok((c.mesh.relay_ca.clone().unwrap_or_default(), src("mesh"))),
        "mesh.port" => Ok((
            c.mesh.port.map(|p| p.to_string()).unwrap_or_default(),
            src("mesh"),
        )),
        "mesh.bind" => Ok((c.mesh.bind.clone().unwrap_or_default(), src("mesh"))),
        "mesh.advertise" => Ok((c.mesh.advertise.join(","), src("mesh"))),
        "threads.quota_mib" => Ok((c.threads.quota_mib.to_string(), src("threads.quota_mib"))),
        "threads.permission_ceiling" => Ok((
            c.threads.permission_ceiling.as_str().to_string(),
            src("threads.permission_ceiling"),
        )),
        "theme.preset" => Ok((c.theme.preset.as_str().to_string(), src("theme"))),
        "keymap.prefix" => Ok((c.keymap.prefix.clone(), src("keymap"))),
        other => Err(format!("unknown configuration key {other:?}")),
    }
}
