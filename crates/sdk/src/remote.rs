//! Remote intervention projection helpers shared by CLI and TUI (P20, #166, A17/A21/A26).
//!
//! Combines fleet reachability, delegated assignment status (including `cancel_pending`),
//! read-only observation vs single-writer takeover state, and pure-ASCII 80-column formatting.

/// Effective remote intervention mode for an observed or controlled session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterventionMode {
    /// Connecting or awaiting initial snapshot.
    Connecting,
    /// Read-only output observation (`WATCH [RO]`).
    ReadOnly,
    /// Exclusive single-writer interactive control (`WRITE [RW]`).
    Write,
    /// Origin requested cancellation after commitment (`CANCEL_PENDING`).
    CancelPending,
}

impl InterventionMode {
    pub const fn ascii_label(self) -> &'static str {
        match self {
            Self::Connecting => "connecting",
            Self::ReadOnly => "WATCH [RO]",
            Self::Write => "WRITE [RW]",
            Self::CancelPending => "CANCEL_PENDING",
        }
    }
}

/// Summary of a remote session and its delegation/control state for CLI and TUI surfaces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteInterventionView {
    pub machine_id: String,
    pub transport: Option<String>,
    pub rtt_ms: Option<u64>,
    pub assignment_phase: Option<String>,
    pub active_writer: Option<String>,
    pub mode: InterventionMode,
}

impl RemoteInterventionView {
    /// Format a pure-ASCII status bar guaranteed to fit cleanly within 80 columns (`09` / A21),
    /// preserving `Ctrl-\ leaves` as the PTY exit hint.
    pub fn format_status_line(&self, max_cols: usize) -> String {
        let peer: String = self.machine_id.chars().take(12).collect();
        let route = match (&self.transport, self.rtt_ms) {
            (Some(t), Some(ms)) => format!("{t} {ms}ms"),
            (Some(t), None) => t.clone(),
            _ => "route?".into(),
        };
        let phase_tag = match self.assignment_phase.as_deref() {
            Some("cancel_pending") => Some("CANCEL_PENDING".to_owned()),
            Some(p) if !p.is_empty() => Some(format!("asgn:{p}")),
            _ => None,
        };
        let mode_label = if phase_tag.as_deref() == Some("CANCEL_PENDING")
            && self.mode == InterventionMode::CancelPending
        {
            "WATCH [RO]".to_owned()
        } else {
            self.mode.ascii_label().to_owned()
        };
        let mut parts = vec![format!("@{peer}"), route, mode_label];
        if let Some(tag) = phase_tag {
            parts.push(tag);
        }
        parts.push("Ctrl-\\ leaves".into());
        let line = format!(" {}", parts.join(" | "));
        if line.len() <= max_cols {
            return line;
        }
        // Compact route if needed to preserve mode, cancel_pending, and Ctrl-\ leaves within 80 cols.
        let mut compact = vec![format!(
            "@{}",
            self.machine_id.chars().take(8).collect::<String>()
        )];
        compact.push(self.mode.ascii_label().to_owned());
        if let Some(p) = self.assignment_phase.as_deref() {
            if p == "cancel_pending" {
                compact.push("CANCEL_PENDING".into());
            } else if !p.is_empty() {
                compact.push(p.to_owned());
            }
        }
        compact.push("Ctrl-\\ leaves".into());
        let compact_line = format!(" {}", compact.join(" | "));
        compact_line.chars().take(max_cols).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_line_fits_80_columns_pure_ascii_with_cancel_pending_and_ctrl_backslash() {
        let view = RemoteInterventionView {
            machine_id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            transport: Some("direct".into()),
            rtt_ms: Some(12),
            assignment_phase: Some("cancel_pending".into()),
            active_writer: Some("peer:aaaa".into()),
            mode: InterventionMode::Write,
        };
        let line = view.format_status_line(80);
        assert!(line.is_ascii(), "must be pure ASCII: {line:?}");
        assert!(
            line.len() <= 80,
            "exceeds 80 cols ({}): {line:?}",
            line.len()
        );
        assert!(line.contains("WRITE [RW]"), "{line:?}");
        assert!(line.contains("CANCEL_PENDING"), "{line:?}");
        assert!(line.contains("Ctrl-\\ leaves"), "{line:?}");
    }

    #[test]
    fn read_only_view_defaults_to_watch_ro() {
        let view = RemoteInterventionView {
            machine_id: "bbbb12345678".into(),
            transport: Some("relay".into()),
            rtt_ms: Some(45),
            assignment_phase: Some("committed".into()),
            active_writer: None,
            mode: InterventionMode::ReadOnly,
        };
        let line = view.format_status_line(80);
        assert!(line.is_ascii());
        assert!(line.len() <= 80);
        assert!(line.contains("WATCH [RO]"));
        assert!(line.contains("asgn:committed"));
        assert!(line.contains("Ctrl-\\ leaves"));
    }
}
