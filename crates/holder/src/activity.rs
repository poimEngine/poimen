//! Background per-session agent activity monitor owned by `poimen-holder` (#642).
//!
//! Evaluates canonical `SessionActivity` (`00 §3`) from structured OSC signals, visible VT screen
//! prompts/thinking indicators, and meaningful content-fingerprint changes (ignoring pure clock or
//! spinner redraws) so the daemon and TUI know the live state of every session — even in hidden
//! tabs or with no TUI connected.

use poimen_protocol::ExitInfo;
use poimen_protocol::activity::{
    OscActivitySignal, SessionActivity, looks_actively_working, looks_waiting_prompt,
    scan_osc_signal, screen_content_fingerprint,
};
use std::time::{Duration, Instant};

/// Keep `working` across brief LLM thinking pauses without flickering to `ongoing`.
const WORKING_WINDOW: Duration = Duration::from_secs(6);

/// Minimum interval between screen-fingerprint scans during continuous high-throughput output.
const SCREEN_SAMPLE_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Debug)]
pub struct HolderActivityTracker {
    osc_hint: Option<SessionActivity>,
    last_fingerprint: Option<u64>,
    last_meaningful_at: Option<Instant>,
    last_sampled_at: Option<Instant>,
    has_ever_produced_output: bool,
}

impl Default for HolderActivityTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl HolderActivityTracker {
    pub fn new() -> Self {
        Self {
            osc_hint: None,
            last_fingerprint: None,
            last_meaningful_at: None,
            last_sampled_at: None,
            has_ever_produced_output: false,
        }
    }

    /// Observe raw PTY bytes as they arrive in `State::append` (fast path: only scans for OSC
    /// escape introducers `ESC ]`).
    pub fn observe_bytes(&mut self, data: &[u8]) {
        if !data.is_empty() {
            self.has_ever_produced_output = true;
        }
        if data.contains(&0x1b)
            && let Some(sig) = scan_osc_signal(data)
        {
            match sig {
                OscActivitySignal::State(st) => self.osc_hint = Some(st),
                OscActivitySignal::Clear => self.osc_hint = None,
            }
        }
    }

    /// Clear transient OSC attention hints when a human/agent writes new input to the PTY.
    pub fn on_user_input(&mut self) {
        if matches!(
            self.osc_hint,
            Some(SessionActivity::Waiting | SessionActivity::Done)
        ) {
            self.osc_hint = None;
        }
    }

    /// Whether enough time has passed to sample the VT screen during an output burst.
    pub fn should_sample_screen(&self, now: Instant) -> bool {
        self.last_sampled_at
            .is_none_or(|t| now.saturating_duration_since(t) >= SCREEN_SAMPLE_INTERVAL)
    }

    /// Update the normalized screen content fingerprint. Pure clock/spinner redraws keep the
    /// fingerprint identical and therefore do NOT bump `last_meaningful_at`.
    pub fn observe_screen(&mut self, lines: &[String], now: Instant) {
        self.last_sampled_at = Some(now);
        let fp = screen_content_fingerprint(lines);
        match self.last_fingerprint {
            None => {
                self.last_fingerprint = Some(fp);
                if self.has_ever_produced_output {
                    self.last_meaningful_at = Some(now);
                }
            }
            Some(prev) if prev != fp => {
                self.last_fingerprint = Some(fp);
                self.last_meaningful_at = Some(now);
                // Substantial new non-prompt output supersedes a prior OSC Done/Waiting hint.
                if !looks_waiting_prompt(lines)
                    && matches!(
                        self.osc_hint,
                        Some(SessionActivity::Waiting | SessionActivity::Done)
                    )
                {
                    self.osc_hint = None;
                }
            }
            Some(_) => {}
        }
    }

    /// Compute the canonical `SessionActivity` right now from exit status, structured OSC hints,
    /// visible screen lines, and meaningful-output recency.
    pub fn evaluate(
        &mut self,
        exit: Option<ExitInfo>,
        lines: Option<&[String]>,
        now: Instant,
    ) -> SessionActivity {
        if let Some(lines) = lines {
            self.observe_screen(lines, now);
        }
        if let Some(exit_info) = exit {
            let waiting_on_screen = lines.is_some_and(looks_waiting_prompt);
            return match exit_info {
                ExitInfo::Code(0) if !waiting_on_screen => SessionActivity::Done,
                _ => SessionActivity::Error,
            };
        }
        if let Some(lines) = lines
            && looks_waiting_prompt(lines)
        {
            return SessionActivity::Waiting;
        }
        if let Some(hint) = self.osc_hint {
            return hint;
        }
        if let Some(lines) = lines
            && looks_actively_working(lines)
        {
            return SessionActivity::Working;
        }
        if let Some(ts) = self.last_meaningful_at
            && now.saturating_duration_since(ts) <= WORKING_WINDOW
        {
            return SessionActivity::Working;
        }
        if lines.is_some() {
            SessionActivity::Ongoing
        } else {
            SessionActivity::UnknownStale
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(src: &[&str]) -> Vec<String> {
        src.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn clock_and_spinner_ticks_do_not_falsely_mark_waiting_or_ongoing_as_working() {
        let mut mon = HolderActivityTracker::new();
        let t0 = Instant::now();
        let prompt = lines(&["agent > ", "clock 14:00:01 ⠋"]);
        mon.observe_bytes(b"agent > ");
        assert_eq!(
            mon.evaluate(None, Some(&prompt), t0),
            SessionActivity::Working
        );

        // After the thinking window elapses, a clock+spinner tick must stay Ongoing, not Working.
        let t_later = t0 + WORKING_WINDOW + Duration::from_secs(2);
        let ticked = lines(&["agent > ", "clock 14:00:10 ⠙"]);
        mon.observe_bytes(b"\rclock 14:00:10");
        assert_eq!(
            mon.evaluate(None, Some(&ticked), t_later),
            SessionActivity::Ongoing
        );

        // An approval prompt with a live clock stays Waiting immediately.
        let waiting_screen = lines(&["Do you want to proceed? [y/N]", "clock 14:00:11 ⠹"]);
        assert_eq!(
            mon.evaluate(
                None,
                Some(&waiting_screen),
                t_later + Duration::from_secs(1)
            ),
            SessionActivity::Waiting
        );
    }

    #[test]
    fn structured_osc_notification_marks_waiting_and_clears_on_user_input() {
        let mut mon = HolderActivityTracker::new();
        let t0 = Instant::now();
        let quiet = lines(&["claude >"]);
        mon.observe_bytes(b"\x1b]9;Waiting for your approval\x07");
        assert_eq!(
            mon.evaluate(None, Some(&quiet), t0),
            SessionActivity::Waiting
        );
        mon.on_user_input();
        assert_eq!(
            mon.evaluate(
                None,
                Some(&quiet),
                t0 + WORKING_WINDOW + Duration::from_secs(1)
            ),
            SessionActivity::Ongoing
        );
    }
}
