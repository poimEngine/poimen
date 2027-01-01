//! Opt-in cumulative measurements of the renderer's coalesced repaint slot.
use std::collections::BTreeSet;
use std::io::{self, Write};
use std::time::{Duration, Instant};

#[derive(Default)]
pub(crate) struct DisplayMetrics {
    high_water: u8,
    dirty_panes_high_water: usize,
    frames_presented: u64,
    last_report: Option<Instant>,
}

impl DisplayMetrics {
    pub fn from_env() -> Option<Self> {
        (std::env::var_os("POIMEN_TUI_DISPLAY_METRICS").as_deref() == Some("1".as_ref()))
            .then(Self::default)
    }

    pub fn observe_pending(&mut self, pending: bool) {
        self.high_water = self.high_water.max(u8::from(pending));
    }

    pub fn presented(&mut self) {
        self.frames_presented = self.frames_presented.saturating_add(1);
    }

    pub fn report_if_due(&mut self) {
        let now = Instant::now();
        if !self.due(now) {
            return;
        }
        self.last_report = Some(now);
        let _ = self.write(&mut io::stderr().lock());
    }

    fn due(&self, now: Instant) -> bool {
        self.frames_presented != 0
            && self
                .last_report
                .is_none_or(|last| now.duration_since(last) >= Duration::from_secs(1))
    }

    fn write(&self, sink: &mut impl Write) -> io::Result<()> {
        writeln!(
            sink,
            "{{\"metric\":\"tui_display_queue\",\"version\":1,\"unit\":\"frames\",\"capacity\":1,\"high_water\":{},\"frames_presented\":{},\"dirty_panes_high_water\":{}}}",
            self.high_water, self.frames_presented, self.dirty_panes_high_water
        )
    }
}

pub(crate) fn mark_dirty<T: Ord>(
    panes: &mut BTreeSet<T>,
    id: T,
    metrics: Option<&mut DisplayMetrics>,
) {
    panes.insert(id);
    if let Some(metrics) = metrics {
        metrics.dirty_panes_high_water = metrics.dirty_panes_high_water.max(panes.len());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalesced_redraws_count_only_presented_frames_and_distinct_panes() {
        let mut metrics = DisplayMetrics::default();
        let now = Instant::now();
        assert!(!metrics.due(now));
        let mut panes = BTreeSet::new();
        for id in [4, 4, 2] {
            mark_dirty(&mut panes, id, Some(&mut metrics));
            metrics.observe_pending(true);
        }
        panes.clear();
        metrics.presented();
        metrics.observe_pending(false);
        assert!(metrics.due(now));
        metrics.last_report = Some(now);
        assert!(!metrics.due(now + Duration::from_millis(999)));
        assert!(metrics.due(now + Duration::from_secs(1)));
        let mut data = Vec::new();
        metrics.write(&mut data).unwrap();
        let snapshot: serde_json::Value = serde_json::from_slice(&data).unwrap();
        assert_eq!(snapshot["high_water"], 1);
        assert_eq!(snapshot["capacity"], 1);
        assert_eq!(snapshot["dirty_panes_high_water"], 2);
        assert_eq!(snapshot["frames_presented"], 1);
    }
}
