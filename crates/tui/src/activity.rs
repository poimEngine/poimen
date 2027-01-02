//! Canonical 8-state agent activity detector (`00 §3`) and unseen attention tracker (#70, #71, #642).

use poimen_domain::session::SessionId;
use poimen_protocol::activity::{
    SessionActivity, looks_actively_working, looks_waiting_prompt, screen_content_fingerprint,
};
use poimen_protocol::holder::ScreenSnapshot;
use poimen_protocol::{ExitInfo, StateInfo, WaitInfo, WaitStatusInfo};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

/// Canonical 8-state operational status (`00 §3`) shown in the Agents panel and Workspace tree.
///
/// Ordering reflects attention urgency (`Waiting` and `Error` first).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AgentActivity {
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
    /// Runtime state needs reconciliation / missing evidence (`--status-stale`).
    UnknownStale,
}

impl From<SessionActivity> for AgentActivity {
    fn from(value: SessionActivity) -> Self {
        match value {
            SessionActivity::Waiting => Self::Waiting,
            SessionActivity::Error => Self::Error,
            SessionActivity::Working => Self::Working,
            SessionActivity::Queued => Self::Queued,
            SessionActivity::Done => Self::Done,
            SessionActivity::Ongoing => Self::Ongoing,
            SessionActivity::Settled => Self::Settled,
            SessionActivity::UnknownStale => Self::UnknownStale,
        }
    }
}

impl From<AgentActivity> for SessionActivity {
    fn from(value: AgentActivity) -> Self {
        match value {
            AgentActivity::Waiting => Self::Waiting,
            AgentActivity::Error => Self::Error,
            AgentActivity::Working => Self::Working,
            AgentActivity::Queued => Self::Queued,
            AgentActivity::Done => Self::Done,
            AgentActivity::Ongoing => Self::Ongoing,
            AgentActivity::Settled => Self::Settled,
            AgentActivity::UnknownStale => Self::UnknownStale,
        }
    }
}

impl AgentActivity {
    pub fn icon(self, ascii: bool) -> &'static str {
        if ascii {
            match self {
                Self::Waiting => "!",
                Self::Error => "x",
                Self::Working => "*",
                Self::Queued => "~",
                Self::Done => "+",
                Self::Ongoing => ".",
                Self::Settled => "-",
                Self::UnknownStale => "?",
            }
        } else {
            match self {
                Self::Waiting => "!",
                Self::Error => "✗",
                Self::Working => "●",
                Self::Queued => "◷",
                Self::Done => "✓",
                Self::Ongoing => "○",
                Self::Settled => "·",
                Self::UnknownStale => "?",
            }
        }
    }

    pub fn label(self) -> &'static str {
        SessionActivity::from(self).as_str()
    }

    pub fn needs_attention(self) -> bool {
        matches!(self, Self::Waiting | Self::Done)
    }
}

/// Extract plain-text lines from a rendered `ScreenSnapshot`.
pub fn screen_plain_lines(screen: &ScreenSnapshot) -> Vec<String> {
    screen
        .lines
        .iter()
        .map(|row| {
            let mut text = String::new();
            for run in &row.runs {
                text.push_str(&run.text);
            }
            text
        })
        .collect()
}

/// Detect whether visible terminal text ends with an approval, permission, quota, or input prompt.
pub fn looks_blocked_prompt(screen: &ScreenSnapshot) -> bool {
    let lines = screen_plain_lines(screen);
    looks_waiting_prompt(&lines)
}

/// Tracks per-session normalized output recency and unseen attention notifications.
#[derive(Debug, Default)]
pub struct ActivityTracker {
    /// `(output_offset, normalized_fingerprint, last_meaningful_change)` per session.
    last_fingerprints: BTreeMap<SessionId, (u64, u64, Instant)>,
    unseen_attention: BTreeSet<SessionId>,
    last_states: BTreeMap<SessionId, AgentActivity>,
    /// When each unseen session started needing attention, in Unix ms, less `SEEN_GRACE_MS`.
    since: BTreeMap<SessionId, u64>,
    /// Sessions that started needing attention since the last `take_entered`.
    entered: Vec<SessionId>,
    /// Sessions this client looked at since the last `take_seen_here`, to tell the daemon.
    seen_here: Vec<SessionId>,
}

/// Keep `working` across short LLM thinking pauses without dropping prematurely to `ongoing`.
const WORKING_WINDOW: Duration = Duration::from_secs(6);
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
        self.observe_with_reported(
            session,
            state,
            screen,
            None,
            has_pending_wait,
            is_focused,
            now,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn observe_with_reported(
        &mut self,
        session: SessionId,
        state: &StateInfo,
        screen: Option<&ScreenSnapshot>,
        reported_activity: Option<SessionActivity>,
        has_pending_wait: bool,
        is_focused: bool,
        now: Instant,
    ) -> AgentActivity {
        let plain_lines = screen.map(screen_plain_lines);
        let screen_waiting = plain_lines.as_deref().is_some_and(looks_waiting_prompt);

        let activity = match state {
            // A clean exit with a question still on screen did not finish its work.
            StateInfo::Exited {
                status: ExitInfo::Code(0),
            } if !screen_waiting && reported_activity != Some(SessionActivity::Waiting) => {
                AgentActivity::Done
            }
            StateInfo::Exited { .. } | StateInfo::Terminated { .. } | StateInfo::Failed => {
                AgentActivity::Error
            }
            StateInfo::Starting => match reported_activity {
                Some(SessionActivity::Queued) => AgentActivity::Queued,
                _ => AgentActivity::Working,
            },
            StateInfo::Running | StateInfo::Stopping => {
                let mut recently_active = false;
                if let (Some(sc), Some(lines)) = (screen, plain_lines.as_deref()) {
                    let fp = screen_content_fingerprint(lines);
                    let prev = self.last_fingerprints.get(&session).copied();
                    match prev {
                        Some((prev_off, prev_fp, ts))
                            if prev_off == sc.output_offset || prev_fp == fp =>
                        {
                            // Pure clock/spinner redraws keep `fp` unchanged and never refresh `ts`.
                            if prev_off != sc.output_offset {
                                self.last_fingerprints
                                    .insert(session, (sc.output_offset, fp, ts));
                            }
                            recently_active = now.saturating_duration_since(ts) <= WORKING_WINDOW;
                        }
                        Some(_) => {
                            self.last_fingerprints
                                .insert(session, (sc.output_offset, fp, now));
                            recently_active = sc.output_offset > 0;
                        }
                        None => {
                            self.last_fingerprints
                                .insert(session, (sc.output_offset, fp, now));
                            recently_active = false;
                        }
                    }
                }
                if has_pending_wait || screen_waiting {
                    AgentActivity::Waiting
                } else if reported_activity == Some(SessionActivity::Waiting) {
                    // Structured OSC/background signal from the holder (even in hidden tabs).
                    AgentActivity::Waiting
                } else if plain_lines.as_deref().is_some_and(looks_actively_working)
                    || recently_active
                {
                    AgentActivity::Working
                } else if let Some(reported) = reported_activity {
                    if screen.is_none() || reported != SessionActivity::UnknownStale {
                        AgentActivity::from(reported)
                    } else {
                        AgentActivity::Ongoing
                    }
                } else if screen.is_none() {
                    AgentActivity::UnknownStale
                } else {
                    AgentActivity::Ongoing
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
        self.last_fingerprints.retain(|k, _| live.contains(k));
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
