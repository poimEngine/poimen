//! Lightweight heuristic agent activity detector and unseen attention tracker (#70, #71).

use poimen_domain::session::SessionId;
use poimen_protocol::holder::ScreenSnapshot;
use poimen_protocol::{ExitInfo, StateInfo, WaitInfo, WaitStatusInfo};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

/// Live operational status of a pane or coding agent shown in the Herdr-style Agents panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AgentActivity {
    /// Needs user or lead attention (approval prompt, password, or active durable wait).
    Blocked,
    /// Actively producing terminal output.
    Working,
    /// Running and quiet (e.g. waiting at prompt).
    Idle,
    /// Running, but there is no screen or wait to judge from: shown instead of a guess.
    Unknown,
    /// Exited cleanly (code 0).
    Done,
    /// Exited with non-zero code, signal, or terminated.
    Exited,
}

impl AgentActivity {
    pub fn icon(self, ascii: bool) -> &'static str {
        if ascii {
            match self {
                Self::Blocked => "!",
                Self::Working => "*",
                Self::Idle => ".",
                Self::Done => "+",
                Self::Exited => "x",
                Self::Unknown => "?",
            }
        } else {
            match self {
                Self::Blocked => "!",
                Self::Working => "●",
                Self::Idle => "○",
                Self::Done => "✓",
                Self::Exited => "✗",
                Self::Unknown => "?",
            }
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Blocked => "blocked",
            Self::Working => "working",
            Self::Idle => "idle",
            Self::Done => "done",
            Self::Exited => "exited",
            Self::Unknown => "unknown",
        }
    }

    pub fn needs_attention(self) -> bool {
        matches!(self, Self::Blocked | Self::Done)
    }
}

/// Detect whether visible terminal text ends with a common approval or interactive block prompt.
pub fn looks_blocked_prompt(screen: &ScreenSnapshot) -> bool {
    let mut non_empty = Vec::new();
    for row in &screen.lines {
        let mut text = String::new();
        for run in &row.runs {
            text.push_str(&run.text);
        }
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            non_empty.push(trimmed.to_ascii_lowercase());
        }
    }
    let tail_start = non_empty.len().saturating_sub(4);
    for line in &non_empty[tail_start..] {
        for pat in [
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
        ] {
            if line.contains(pat) {
                return true;
            }
        }
    }
    false
}

/// Tracks per-session output recency and unseen attention notifications.
#[derive(Debug, Default)]
pub struct ActivityTracker {
    last_offsets: BTreeMap<SessionId, (u64, Instant)>,
    unseen_attention: BTreeSet<SessionId>,
    last_states: BTreeMap<SessionId, AgentActivity>,
    /// When each unseen session started needing attention, in Unix ms, less `SEEN_GRACE_MS`.
    since: BTreeMap<SessionId, u64>,
    /// Sessions that started needing attention since the last `take_entered`.
    entered: Vec<SessionId>,
    /// Sessions this client looked at since the last `take_seen_here`, to tell the daemon.
    seen_here: Vec<SessionId>,
}

const WORKING_WINDOW: Duration = Duration::from_secs(3);
/// Each client notices a state on its own refresh. A look this close before it still counts,
/// so a state seen in one client is not shown as new in another that noticed it a moment later.
const SEEN_GRACE_MS: u64 = 3_000;

fn wall_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

impl ActivityTracker {
    pub fn observe(
        &mut self,
        session: SessionId,
        state: &StateInfo,
        screen: Option<&ScreenSnapshot>,
        has_pending_wait: bool,
        is_focused: bool,
        now: Instant,
    ) -> AgentActivity {
        let activity = match state {
            // A clean exit with a question still on screen did not finish its work.
            StateInfo::Exited {
                status: ExitInfo::Code(0),
            } if !screen.is_some_and(looks_blocked_prompt) => AgentActivity::Done,
            StateInfo::Exited { .. } | StateInfo::Terminated { .. } | StateInfo::Failed => {
                AgentActivity::Exited
            }
            StateInfo::Starting => AgentActivity::Working,
            StateInfo::Running | StateInfo::Stopping => {
                let mut recently_active = false;
                if let Some(sc) = screen {
                    let prev = self.last_offsets.get(&session).copied();
                    match prev {
                        Some((off, ts)) if off == sc.output_offset => {
                            recently_active = now.saturating_duration_since(ts) <= WORKING_WINDOW;
                        }
                        _ => {
                            self.last_offsets.insert(session, (sc.output_offset, now));
                            // Treat newly observed non-zero output as active.
                            recently_active = sc.output_offset > 0 && prev.is_some();
                        }
                    }
                }
                if has_pending_wait || screen.is_some_and(looks_blocked_prompt) {
                    AgentActivity::Blocked
                } else if recently_active {
                    AgentActivity::Working
                } else if screen.is_none() {
                    AgentActivity::Unknown
                } else {
                    AgentActivity::Idle
                }
            }
        };

        let prev = self.last_states.insert(session, activity);
        if is_focused {
            self.mark_seen(session);
        } else if activity.needs_attention() && prev != Some(activity) {
            if self.unseen_attention.insert(session) {
                self.since
                    .insert(session, wall_ms().saturating_sub(SEEN_GRACE_MS));
                self.entered.push(session);
            }
        } else if !activity.needs_attention() {
            self.unseen_attention.remove(&session);
            self.since.remove(&session);
        }

        activity
    }

    /// This client looked at `session`. The daemon is told on the next `take_seen_here`.
    pub fn mark_seen(&mut self, session: SessionId) {
        if self.unseen_attention.remove(&session) {
            self.since.remove(&session);
            self.seen_here.push(session);
        }
    }

    /// Another client, or this one, looked at `session` at `at_ms`: if that was after it started
    /// needing attention, it is no longer unseen here either. Returns whether it changed.
    pub fn apply_seen(&mut self, session: SessionId, at_ms: u64) -> bool {
        if self
            .since
            .get(&session)
            .is_some_and(|&since| at_ms >= since)
        {
            self.unseen_attention.remove(&session);
            self.since.remove(&session);
            return true;
        }
        false
    }

    /// Sessions that just started needing attention, each once: what to notify about.
    pub fn take_entered(&mut self) -> Vec<SessionId> {
        std::mem::take(&mut self.entered)
    }

    /// Sessions this client just looked at: what to tell the daemon.
    pub fn take_seen_here(&mut self) -> Vec<SessionId> {
        std::mem::take(&mut self.seen_here)
    }

    pub fn unseen_count(&self) -> usize {
        self.unseen_attention.len()
    }

    pub fn unseen_sessions(&self) -> &BTreeSet<SessionId> {
        &self.unseen_attention
    }

    pub fn next_attention_session(&self, current: Option<SessionId>) -> Option<SessionId> {
        let mut candidates: Vec<SessionId> = self.unseen_attention.iter().copied().collect();
        if candidates.is_empty() {
            candidates = self
                .last_states
                .iter()
                .filter_map(|(&sid, &act)| act.needs_attention().then_some(sid))
                .collect();
        }
        if candidates.is_empty() {
            return None;
        }
        if let Some(cur) = current
            && let Some(pos) = candidates.iter().position(|&s| s == cur)
        {
            return Some(candidates[(pos + 1) % candidates.len()]);
        }
        Some(candidates[0])
    }

    pub fn prune(&mut self, live: &BTreeSet<SessionId>) {
        self.last_offsets.retain(|k, _| live.contains(k));
        self.unseen_attention.retain(|k| live.contains(k));
        self.last_states.retain(|k, _| live.contains(k));
        self.since.retain(|k, _| live.contains(k));
        self.entered.retain(|k| live.contains(k));
        self.seen_here.retain(|k| live.contains(k));
    }
}

/// Check whether `pane_id` currently has an open pending durable wait.
pub fn pane_has_pending_wait(pane_id: Option<&str>, waits: &[WaitInfo]) -> bool {
    let Some(pid) = pane_id else {
        return false;
    };
    waits
        .iter()
        .any(|w| w.status == WaitStatusInfo::Pending && w.waiter.to_string() == pid)
}
