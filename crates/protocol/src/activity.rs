//! Canonical 8-state agent activity language (`00 §3`) and shared terminal/OSC classifiers (#642).
//!
//! Shared between `poimen-holder` (background evaluation for every live session, even in hidden
//! tabs or with no TUI attached), `poimen-daemon` (propagation in `SessionInfo`), and `poimen-tui`.

use serde::{Deserialize, Serialize};

/// Canonical 8-state operational language from contract `00 §3`.
///
/// Ordering reflects attention priority (`Waiting` and `Error` first).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionActivity {
    /// Waiting for approval, user input, or provider limit (`--status-waiting`).
    Waiting,
    /// Known failure; inspect before retry (`--status-error`).
    Error,
    /// Actively executing (`--status-working`).
    Working,
    /// Waiting for concurrency or RAM capacity (`--status-queued`).
    Queued,
    /// Finished; awaiting review (`--status-done`).
    Done,
    /// Open session or thread; quiet / not streaming (`--status-ongoing`).
    Ongoing,
    /// Acknowledged and removed from active work (`--status-settled`).
    Settled,
    /// Runtime state needs reconciliation or evidence is unavailable (`--status-stale`).
    #[serde(other)]
    UnknownStale,
}

impl SessionActivity {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::Queued => "queued",
            Self::Waiting => "waiting",
            Self::Done => "done",
            Self::Settled => "settled",
            Self::Ongoing => "ongoing",
            Self::Error => "error",
            Self::UnknownStale => "unknown_stale",
        }
    }

    pub fn from_hook_name(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "working" | "running" => Some(Self::Working),
            "queued" => Some(Self::Queued),
            "waiting" | "blocked" | "approval" | "input" => Some(Self::Waiting),
            "done" | "completed" | "finished" => Some(Self::Done),
            "settled" => Some(Self::Settled),
            "ongoing" | "idle" | "ready" => Some(Self::Ongoing),
            "error" | "failed" => Some(Self::Error),
            "unknown_stale" | "unknown" | "stale" => Some(Self::UnknownStale),
            _ => None,
        }
    }
}

/// Structured terminal signal parsed from raw PTY OSC sequences (takes precedence over heuristics).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OscActivitySignal {
    /// Explicit canonical state signal (e.g. OSC 9/777/99 attention or OSC 1337 hook).
    State(SessionActivity),
    /// Explicit progress clear (e.g. OSC `9;4;0`).
    Clear,
}

/// Scan raw PTY output bytes for structured OSC activity/attention signals:
/// - `ESC ] 1337 ; poimen_state=<state> (BEL|ST)` explicit hook
/// - `ESC ] 9 ; 4 ; <mode> [; <pct>] (BEL|ST)` ConEmu/Windows Terminal progress
/// - `ESC ] 9 ; <msg> (BEL|ST)` iTerm2/Ghostty/Claude/Codex notification
/// - `ESC ] 777 ; notify ; <title> ; <body> (BEL|ST)` desktop notification
/// - `ESC ] 99 ; ... ; <body> (BEL|ST)` Kitty notification
///
/// Returns the latest structured signal present in `raw`, if any.
pub fn scan_osc_signal(raw: &[u8]) -> Option<OscActivitySignal> {
    let mut latest = None;
    let mut i = 0;
    while i + 2 < raw.len() {
        if raw[i] == 0x1b && raw[i + 1] == b']' {
            let start = i + 2;
            let mut end = start;
            let mut next = raw.len();
            while end < raw.len() {
                if raw[end] == 0x07 {
                    next = end + 1;
                    break;
                }
                if raw[end] == 0x1b && end + 1 < raw.len() && raw[end + 1] == b'\\' {
                    next = end + 2;
                    break;
                }
                end += 1;
            }
            if next <= raw.len()
                && end > start
                && let Ok(payload) = std::str::from_utf8(&raw[start..end])
                && let Some(sig) = parse_osc_payload(payload)
            {
                latest = Some(sig);
            }
            i = next;
        } else {
            i += 1;
        }
    }
    latest
}

fn parse_osc_payload(payload: &str) -> Option<OscActivitySignal> {
    if let Some(rest) = payload.strip_prefix("1337;") {
        for part in rest.split(';') {
            if let Some(val) = part
                .strip_prefix("poimen_state=")
                .or_else(|| part.strip_prefix("SetUserVar=poimen_state="))
                && let Some(state) = SessionActivity::from_hook_name(val)
            {
                return Some(OscActivitySignal::State(state));
            }
        }
        return None;
    }
    if let Some(rest) = payload.strip_prefix("9;4;") {
        let mode = rest.split(';').next().unwrap_or("").trim();
        return match mode {
            "0" => Some(OscActivitySignal::Clear),
            "1" | "3" => Some(OscActivitySignal::State(SessionActivity::Working)),
            "2" => Some(OscActivitySignal::State(SessionActivity::Error)),
            "4" => Some(OscActivitySignal::State(SessionActivity::Waiting)),
            _ => None,
        };
    }
    if let Some(body) = payload.strip_prefix("9;") {
        return classify_notification_text(body);
    }
    if let Some(rest) = payload.strip_prefix("777;notify;") {
        return classify_notification_text(rest);
    }
    if let Some(rest) = payload.strip_prefix("99;") {
        // Kitty desktop notification: `99;params;body`
        if let Some((_, body)) = rest.split_once(';') {
            return classify_notification_text(body);
        }
    }
    None
}

fn classify_notification_text(text: &str) -> Option<OscActivitySignal> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let low = trimmed.to_ascii_lowercase();
    if low.contains("error") || low.contains("failed") || low.contains("crashed") {
        Some(OscActivitySignal::State(SessionActivity::Error))
    } else if low.contains("approval")
        || low.contains("permission")
        || low.contains("waiting")
        || low.contains("confirm")
        || low.contains("input")
        || low.contains("question")
        || low.contains("proceed")
    {
        Some(OscActivitySignal::State(SessionActivity::Waiting))
    } else if low.contains("done") || low.contains("complete") || low.contains("finished") {
        Some(OscActivitySignal::State(SessionActivity::Done))
    } else {
        // Generic agent attention notification (e.g. Claude/Codex bell notification).
        Some(OscActivitySignal::State(SessionActivity::Waiting))
    }
}

/// Detect whether the visible bottom lines of a terminal screen show an interactive approval,
/// permission, confirmation, quota-wait, or password prompt across major coding-agent CLIs
/// (Claude Code, Codex, Gemini CLI, OpenCode, Copilot, Cursor Agent, Aider, Pi) and shells.
pub fn looks_waiting_prompt(lines: &[String]) -> bool {
    let non_empty: Vec<String> = lines
        .iter()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .map(|l| l.to_ascii_lowercase())
        .collect();
    let tail_start = non_empty.len().saturating_sub(6);
    for line in &non_empty[tail_start..] {
        for pat in [
            // Generic interactive & shell confirmation prompts
            "[y/n]",
            "(y/n)",
            "approve?",
            "allow once",
            "allow always",
            "do you want to proceed",
            "press enter to continue",
            "waiting for approval",
            "waiting for input",
            "password:",
            "continue? [",
            "confirm? [",
            // Claude Code
            "do you want to make this edit",
            "do you want to create",
            "do you want to run",
            "allow for this session",
            "yes, allow",
            "tell claude what to do differently",
            // Codex CLI
            "approve and run",
            "would you like to run the following command",
            "approve this command",
            "yes, proceed",
            "press enter to confirm",
            // Gemini CLI
            "allow execution of",
            "waiting for user confirmation",
            // OpenCode / Aider / Copilot / Cursor / Pi
            "permission required",
            "run shell command?",
            "apply edit?",
            "create file?",
            "add to chat?",
            "allow this tool",
            // Provider quota / rate-limit waits
            "rate limit exceeded",
            "quota exceeded",
            "waiting for quota",
        ] {
            if line.contains(pat) {
                return true;
            }
        }
    }
    false
}

fn contains_braille_spinner(s: &str) -> bool {
    s.chars().any(|c| ('\u{2800}'..='\u{28ff}').contains(&c))
}

/// Detect whether the bottom lines explicitly indicate an agent is actively thinking/streaming/
/// running tools (preventing premature drop to `ongoing` during short LLM thinking pauses).
/// Always returns `false` when a waiting/approval prompt is present.
pub fn looks_actively_working(lines: &[String]) -> bool {
    if looks_waiting_prompt(lines) {
        return false;
    }
    let non_empty: Vec<&str> = lines
        .iter()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect();
    let tail_start = non_empty.len().saturating_sub(6);
    for line in &non_empty[tail_start..] {
        let low = line.to_ascii_lowercase();
        for marker in [
            "esc to interrupt",
            "ctrl+c to interrupt",
            "thinking...",
            "thinking…",
            "reasoning...",
            "reasoning…",
            "generating...",
            "generating…",
            "running tool",
            "streaming...",
        ] {
            if low.contains(marker) {
                return true;
            }
        }
        if contains_braille_spinner(line) {
            for verb in [
                "thinking",
                "working",
                "reading",
                "editing",
                "searching",
                "running",
                "planning",
                "analyzing",
                "generating",
                "compiling",
                "testing",
                "updating",
                "writing",
                "fetching",
                "indexing",
                "building",
            ] {
                if low.contains(verb) {
                    return true;
                }
            }
        }
    }
    false
}

fn is_spinner_or_bar_char(c: char) -> bool {
    ('\u{2800}'..='\u{28ff}').contains(&c)
        || matches!(
            c,
            '◐' | '◓'
                | '◑'
                | '◒'
                | '◴'
                | '◷'
                | '◶'
                | '◵'
                | '⠋'
                | '⠙'
                | '⠹'
                | '⠸'
                | '⠼'
                | '⠴'
                | '⠦'
                | '⠧'
                | '⠇'
                | '⠏'
                | '━'
                | '─'
                | '═'
                | '█'
                | '▓'
                | '▒'
                | '░'
                | '▏'
                | '▎'
                | '▍'
                | '▌'
                | '▋'
                | '▊'
                | '▉'
        )
}

fn is_clock_or_timer_token(tok: &str) -> bool {
    let t = tok.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | ',' | ';' | '·' | '|'));
    if t.is_empty() {
        return false;
    }
    // HH:MM or HH:MM:SS (optional AM/PM suffix stripped earlier or attached)
    let parts: Vec<&str> = t.split(':').collect();
    if (parts.len() == 2 || parts.len() == 3)
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.len() <= 2 && p.chars().all(|c| c.is_ascii_digit()))
    {
        return true;
    }
    // Elapsed duration tokens like `12s`, `3.4s`, `2m`, `1h`, `450ms`
    for suffix in ["ms", "s", "m", "h"] {
        if let Some(num) = t.strip_suffix(suffix)
            && !num.is_empty()
            && num.chars().all(|c| c.is_ascii_digit() || c == '.')
            && num.chars().any(|c| c.is_ascii_digit())
        {
            return true;
        }
    }
    // Percentage tokens like `42%`
    if let Some(num) = t.strip_suffix('%')
        && !num.is_empty()
        && num.chars().all(|c| c.is_ascii_digit() || c == '.')
    {
        return true;
    }
    false
}

/// Stable 64-bit content fingerprint of visible screen lines that ignores wall-clock ticks
/// (`14:32:01`), elapsed timers (`12s`), percentage counters, braille spinners, and progress bars.
///
/// Used so a status bar ticking a clock or spinning while an agent waits for input does NOT count
/// as meaningful new output.
pub fn screen_content_fingerprint(lines: &[String]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mix = |h: &mut u64, byte: u8| {
        *h ^= u64::from(byte);
        *h = h.wrapping_mul(0x0000_0100_0000_01b3);
    };
    for line in lines {
        let mut wrote_token = false;
        for raw_tok in line.split_whitespace() {
            let cleaned: String = raw_tok
                .chars()
                .filter(|&c| !is_spinner_or_bar_char(c))
                .collect();
            if cleaned.is_empty() || is_clock_or_timer_token(&cleaned) {
                continue;
            }
            if wrote_token {
                mix(&mut hash, b' ');
            }
            for b in cleaned.as_bytes() {
                mix(&mut hash, *b);
            }
            wrote_token = true;
        }
        if wrote_token {
            mix(&mut hash, b'\n');
        }
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(src: &[&str]) -> Vec<String> {
        src.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn canonical_state_names_and_roundtrip_match_contract_00() {
        let all = [
            (SessionActivity::Working, "working"),
            (SessionActivity::Queued, "queued"),
            (SessionActivity::Waiting, "waiting"),
            (SessionActivity::Done, "done"),
            (SessionActivity::Settled, "settled"),
            (SessionActivity::Ongoing, "ongoing"),
            (SessionActivity::Error, "error"),
            (SessionActivity::UnknownStale, "unknown_stale"),
        ];
        for (state, name) in all {
            assert_eq!(state.as_str(), name);
            let json = serde_json::to_string(&state).unwrap();
            assert_eq!(json, format!("\"{name}\""));
            let back: SessionActivity = serde_json::from_str(&json).unwrap();
            assert_eq!(back, state);
            assert_eq!(SessionActivity::from_hook_name(name), Some(state));
        }
        let unknown: SessionActivity = serde_json::from_str("\"future_state\"").unwrap();
        assert_eq!(unknown, SessionActivity::UnknownStale);
    }

    #[test]
    fn osc_signals_parse_hooks_progress_and_notifications() {
        assert_eq!(
            scan_osc_signal(b"hello \x1b]1337;poimen_state=waiting\x07 world"),
            Some(OscActivitySignal::State(SessionActivity::Waiting))
        );
        assert_eq!(
            scan_osc_signal(b"\x1b]9;4;1;50\x1b\\"),
            Some(OscActivitySignal::State(SessionActivity::Working))
        );
        assert_eq!(
            scan_osc_signal(b"\x1b]9;4;0\x07"),
            Some(OscActivitySignal::Clear)
        );
        assert_eq!(
            scan_osc_signal(b"\x1b]9;Claude needs your permission to run bash\x07"),
            Some(OscActivitySignal::State(SessionActivity::Waiting))
        );
        assert_eq!(
            scan_osc_signal(b"\x1b]777;notify;Codex;Task completed\x07"),
            Some(OscActivitySignal::State(SessionActivity::Done))
        );
        assert_eq!(
            scan_osc_signal(b"\x1b]99;i=1;Build failed with error\x1b\\"),
            Some(OscActivitySignal::State(SessionActivity::Error))
        );
    }

    #[test]
    fn multi_cli_waiting_and_working_detection_handles_claude_codex_gemini_opencode() {
        // Claude Code approval prompt
        assert!(looks_waiting_prompt(&lines(&[
            "Bash(cargo test)",
            "Do you want to proceed?",
            "1. Yes",
            "2. Yes, allow for this session",
        ])));
        // Codex CLI command approval
        assert!(looks_waiting_prompt(&lines(&[
            "Would you like to run the following command?",
            "$ git status",
            "Press Enter to confirm",
        ])));
        // Gemini CLI tool execution
        assert!(looks_waiting_prompt(&lines(&[
            "Allow execution of: shell_command",
            "1. Yes, allow once",
        ])));
        // OpenCode permission prompt
        assert!(looks_waiting_prompt(&lines(&[
            "Permission required: write crates/tui/src/lib.rs",
            "Allow once / Allow always / Reject",
        ])));
        // Active thinking / streaming without waiting prompt
        assert!(looks_actively_working(&lines(&[
            "⠋ Thinking about daemon reconnect... (esc to interrupt)",
        ])));
        // Waiting prompt overrides spinner
        assert!(!looks_actively_working(&lines(&[
            "⠋ Thinking... 14:32:01",
            "Do you want to proceed? [y/N]",
        ])));
    }

    #[test]
    fn clock_and_spinner_redraws_do_not_change_content_fingerprint() {
        let a = lines(&["claude > ready", "status: ⠋ 14:32:01 (12s) ████░░░░ 50%"]);
        let b = lines(&["claude > ready", "status: ⠙ 14:32:02 (13s) █████░░░ 55%"]);
        let c = lines(&[
            "claude > ready",
            "Edited crates/tui/src/activity.rs",
            "status: ⠙ 14:32:02 (13s)",
        ]);
        assert_eq!(
            screen_content_fingerprint(&a),
            screen_content_fingerprint(&b)
        );
        assert_ne!(
            screen_content_fingerprint(&a),
            screen_content_fingerprint(&c)
        );
    }
}
