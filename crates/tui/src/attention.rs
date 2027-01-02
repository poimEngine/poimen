//! Global Attention Inbox aggregator (`!`, `Ctrl-b !`, `:inbox`, `:attention`, #643).
//!
//! Unifies every actionable item across PTY sessions, `:chat` pending permissions/questions,
//! `:work` workflows, failed/completed sessions, and pending network joins into one urgency-sorted
//! queue with snooze + automatic wake-on-reentry (`02 §3.3`) and strict trailing status (`00` Rule 9).

use crate::activity::AgentActivity;
use crate::layout::SessionSummary;
use poimen_domain::session::SessionId;
use poimen_protocol::PendingJoinInfo;
use poimen_protocol::v2::Uuid;
use std::collections::{BTreeMap, BTreeSet};

/// Urgency rank inside the Global Attention Inbox (lower sorts first).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AttentionPriority {
    /// Pending approval or question inside a `:chat` thread.
    ChatRequest = 0,
    /// Live PTY session in `waiting` state (approval prompt, input wait, or durable wait).
    PtyWaiting = 1,
    /// Open `:work` question or session in `error` state needing inspection.
    WorkOrError = 2,
    /// Session finished cleanly (`done`) and awaiting review.
    DoneUnreviewed = 3,
    /// Pending Poimen network pairing request.
    NetworkPending = 4,
}

/// Stable identifier used for snooze tracking and deduplication.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum AttentionKey {
    ChatRequest(Uuid),
    PtySession(SessionId),
    WorkQuestion(String),
    NetworkJoin(String),
}

/// Exact context jumped to when opening, approving, or replying to an inbox item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttentionTarget {
    ChatThread {
        workspace: String,
        thread: Uuid,
        is_permission: bool,
    },
    PtySession(SessionId),
    WorkWorkspace {
        workspace: String,
    },
    NetworkJoin {
        who: String,
    },
}

/// Lightweight signal exported by `ChatDock` for pending `:chat` permissions/questions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatAttentionSignal {
    pub workspace: String,
    pub thread: Uuid,
    pub request: Uuid,
    pub title: String,
    pub summary: String,
    pub is_permission: bool,
}

/// One aggregated row in the Global Attention Inbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttentionItem {
    pub key: AttentionKey,
    pub priority: AttentionPriority,
    /// Primary human identity rendered on the LEFT (no company names, `00` Rule 10).
    pub source: String,
    /// Short location/channel tag (e.g. `w1:t2`, `chat`, `work`, `net`).
    pub context: String,
    /// Sanitized single-line description of what needs attention.
    pub summary: String,
    /// Canonical `00 §3` state rendered TRAILING on the RIGHT (`00` Rule 9).
    pub status: AgentActivity,
    pub target: AttentionTarget,
    pub unseen: bool,
    pub snoozed: bool,
}

/// Global Attention Inbox state owned by `ViewState`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AttentionInbox {
    pub items: Vec<AttentionItem>,
    pub show_snoozed: bool,
    snoozed: BTreeMap<AttentionKey, AgentActivity>,
    last_pty_states: BTreeMap<SessionId, AgentActivity>,
}

/// Strip ANSI escape sequences and control characters so untrusted agent/peer strings can never
/// corrupt the terminal grid or forge borders.
pub fn sanitize_inline(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    let mut prev_space = true;
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            }
            continue;
        }
        if ch.is_control() || ch == '\t' || ch == '\n' || ch == '\r' {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
            continue;
        }
        if ch == ' ' {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out.trim_end().to_string()
}

impl AttentionInbox {
    /// Rebuild the unified inbox from all live TUI sources, reconciling auto-wake on snoozed
    /// sessions that re-enter `waiting` (`02 §3.3`).
    pub fn rebuild(
        &mut self,
        sessions: &[SessionSummary],
        unseen_pty: &BTreeSet<SessionId>,
        chat_signals: &[ChatAttentionSignal],
        work_waiting: Option<(&str, &str)>,
        pending_joins: &[PendingJoinInfo],
    ) {
        // Auto-wake rule (02 §3.3): if a snoozed PTY leaves Waiting and later re-enters Waiting,
        // clear its snooze automatically so a fresh approval prompt is never hidden.
        let mut live_ids = BTreeSet::new();
        for s in sessions {
            live_ids.insert(s.id);
            let prev = self.last_pty_states.insert(s.id, s.activity);
            if s.activity == AgentActivity::Waiting
                && prev.is_some_and(|p| p != AgentActivity::Waiting)
            {
                self.snoozed.remove(&AttentionKey::PtySession(s.id));
            }
        }
        self.last_pty_states.retain(|id, _| live_ids.contains(id));

        let mut items = Vec::new();
        let mut active_keys = BTreeSet::new();

        // 1. Pending `:chat` approvals and questions.
        for sig in chat_signals {
            let key = AttentionKey::ChatRequest(sig.request);
            active_keys.insert(key.clone());
            let snoozed = self.snoozed.contains_key(&key);
            let source = {
                let clean = sanitize_inline(&sig.title);
                if clean.is_empty() {
                    "Chat thread".to_string()
                } else {
                    clean
                }
            };
            let summary = {
                let clean = sanitize_inline(&sig.summary);
                if clean.is_empty() {
                    if sig.is_permission {
                        "Approval requested".to_string()
                    } else {
                        "Question waiting for reply".to_string()
                    }
                } else {
                    clean
                }
            };
            items.push(AttentionItem {
                key,
                priority: AttentionPriority::ChatRequest,
                source,
                context: format!("chat {}", sanitize_inline(&sig.workspace)),
                summary,
                status: AgentActivity::Waiting,
                target: AttentionTarget::ChatThread {
                    workspace: sig.workspace.clone(),
                    thread: sig.thread,
                    is_permission: sig.is_permission,
                },
                unseen: !snoozed,
                snoozed,
            });
        }

        // 2. PTY sessions in Waiting, Error, or Done states.
        for s in sessions {
            let (priority, summary) = match s.activity {
                AgentActivity::Waiting => (
                    AttentionPriority::PtyWaiting,
                    "Waiting for approval or input".to_string(),
                ),
                AgentActivity::Error => (
                    AttentionPriority::WorkOrError,
                    "Session exited with an error".to_string(),
                ),
                AgentActivity::Done => (
                    AttentionPriority::DoneUnreviewed,
                    "Finished; ready for review".to_string(),
                ),
                _ => continue,
            };
            let key = AttentionKey::PtySession(s.id);
            active_keys.insert(key.clone());
            let snoozed = self.snoozed.contains_key(&key);
            let base_name = s
                .names
                .pane
                .as_deref()
                .or(s.agent_name.as_deref())
                .or(s.pane_id.as_deref())
                .map(sanitize_inline)
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| s.id.to_string());
            let source = match s.mark {
                Some(m) => format!("[{m}] {base_name}"),
                None => base_name,
            };
            let context = match (s.workspace, s.tab) {
                (Some(w), Some(t)) => format!("{w}:t{}", t.number()),
                (Some(w), None) => w.to_string(),
                _ => s.id.to_string(),
            };
            items.push(AttentionItem {
                key,
                priority,
                source,
                context,
                summary,
                status: s.activity,
                target: AttentionTarget::PtySession(s.id),
                unseen: unseen_pty.contains(&s.id) && !snoozed,
                snoozed,
            });
        }

        // 3. Open `:work` workflow question or waiting run.
        if let Some((ws, detail)) = work_waiting {
            let key = AttentionKey::WorkQuestion(ws.to_string());
            active_keys.insert(key.clone());
            let snoozed = self.snoozed.contains_key(&key);
            items.push(AttentionItem {
                key,
                priority: AttentionPriority::WorkOrError,
                source: format!("Work {ws}"),
                context: "work".to_string(),
                summary: sanitize_inline(detail),
                status: AgentActivity::Waiting,
                target: AttentionTarget::WorkWorkspace {
                    workspace: ws.to_string(),
                },
                unseen: !snoozed,
                snoozed,
            });
        }

        // 4. Pending Poimen network pairing requests.
        for req in pending_joins {
            let who = format!("{}@{}", req.member, req.code);
            let key = AttentionKey::NetworkJoin(who.clone());
            active_keys.insert(key.clone());
            let snoozed = self.snoozed.contains_key(&key);
            let short_id: String = req.member.chars().take(12).collect();
            items.push(AttentionItem {
                key,
                priority: AttentionPriority::NetworkPending,
                source: format!("Peer {}", sanitize_inline(&short_id)),
                context: "net".to_string(),
                summary: format!("Join request code {}", sanitize_inline(&req.code)),
                status: AgentActivity::Waiting,
                target: AttentionTarget::NetworkJoin { who },
                unseen: !snoozed,
                snoozed,
            });
        }

        // Keep snooze entries for currently active items (and PTY sessions that remain live).
        self.snoozed.retain(|k, _| match k {
            AttentionKey::PtySession(sid) => live_ids.contains(sid),
            other => active_keys.contains(other),
        });

        items.sort_by(|a, b| {
            (a.snoozed, a.priority, &a.source, &a.key)
                .cmp(&(b.snoozed, b.priority, &b.source, &b.key))
        });
        self.items = items;
    }

    /// Items visible in the inbox list (omits snoozed items unless `show_snoozed` is toggled on).
    pub fn visible_items(&self) -> Vec<&AttentionItem> {
        self.items
            .iter()
            .filter(|item| self.show_snoozed || !item.snoozed)
            .collect()
    }

    /// Number of non-snoozed actionable items (drives the global `!N` header badge).
    pub fn active_count(&self) -> usize {
        self.items.iter().filter(|item| !item.snoozed).count()
    }

    pub fn snoozed_count(&self) -> usize {
        self.items.iter().filter(|item| item.snoozed).count()
    }

    /// Snooze or unsnooze the item at `visible_index`. Returns `Some((verb, source))`.
    pub fn toggle_snooze(&mut self, visible_index: usize) -> Option<(&'static str, String)> {
        let (key, status, source) = {
            let visible = self.visible_items();
            let item = visible.get(visible_index)?;
            (item.key.clone(), item.status, item.source.clone())
        };
        let verb = if self.snoozed.remove(&key).is_some() {
            "unsnoozed"
        } else {
            self.snoozed.insert(key.clone(), status);
            "snoozed"
        };
        for item in &mut self.items {
            if item.key == key {
                item.snoozed = self.snoozed.contains_key(&key);
                if item.snoozed {
                    item.unseen = false;
                }
            }
        }
        self.items.sort_by(|a, b| {
            (a.snoozed, a.priority, &a.source, &a.key)
                .cmp(&(b.snoozed, b.priority, &b.source, &b.key))
        });
        Some((verb, source))
    }

    pub fn toggle_show_snoozed(&mut self) {
        self.show_snoozed = !self.show_snoozed;
    }
}

/// Format an inbox row with identity + context + summary on the LEFT and canonical status + icon
/// TRAILING on the RIGHT (`00` Rule 9). Never places status icons at the start of the row.
pub fn format_attention_row(
    item: &AttentionItem,
    selected: bool,
    width: usize,
    ascii: bool,
) -> (String, String) {
    let cursor = if selected { ">" } else { " " };
    let icon = item.status.icon(ascii);
    let label = item.status.label();
    let trailing = if item.snoozed {
        format!("snoozed {label} {icon}")
    } else {
        format!("{label} {icon}")
    };
    let trailing_w = trailing.chars().count();
    let left_budget = width.saturating_sub(trailing_w + 2);
    let sep = if ascii { "-" } else { "·" };
    let raw_left = format!(
        "{cursor} {} [{}] {sep} {}",
        item.source, item.context, item.summary
    );
    let left = truncate_chars(&raw_left, left_budget);
    (left, trailing)
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    if max_chars == 1 {
        return "~".to_string();
    }
    let mut out: String = text.chars().take(max_chars - 1).collect();
    out.push('~');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_inline_strips_ansi_osc_and_control_bytes() {
        let dirty = "\x1b[31mEvil\x1b[0m\t\x1b]9;spoof\x07\nline\x00two";
        assert_eq!(sanitize_inline(dirty), "Evil line two");
    }

    #[test]
    fn trailing_status_row_never_leads_with_status_icon() {
        let item = AttentionItem {
            key: AttentionKey::PtySession(SessionId::new(1)),
            priority: AttentionPriority::PtyWaiting,
            source: "[Cl] coder-1".into(),
            context: "w1:t2".into(),
            summary: "Waiting for approval or input".into(),
            status: AgentActivity::Waiting,
            target: AttentionTarget::PtySession(SessionId::new(1)),
            unseen: true,
            snoozed: false,
        };
        let (left, right) = format_attention_row(&item, true, 76, true);
        assert!(left.starts_with("> [Cl] coder-1"), "{left}");
        assert_eq!(right, "waiting !");
        assert!(left.is_ascii() && right.is_ascii());
        assert!(left.chars().count() + right.chars().count() + 2 <= 76);
    }
}
