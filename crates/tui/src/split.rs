//! Pure binary split-tree layout engine with pane focus cycling and zoom.

use poimen_domain::session::SessionId;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use std::collections::BTreeSet;

/// Orientation of a split container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitAxis {
    /// Side-by-side split (left | right).
    Vertical,
    /// Stacked split (top / bottom).
    Horizontal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SplitNode {
    Leaf(SessionId),
    Split {
        axis: SplitAxis,
        /// Share of the area given to `first`, in percent (`MIN_RATIO..=MAX_RATIO`).
        ratio: u16,
        first: Box<SplitNode>,
        second: Box<SplitNode>,
    },
}

/// Smallest share a pane keeps, so it stays readable at 80x24.
// ponytail: a percentage, not cells; switch to a cell minimum if very large terminals need it.
pub const MIN_RATIO: u16 = 20;
pub const MAX_RATIO: u16 = 80;
/// How far one keyboard step moves a separator.
pub const RATIO_STEP: u16 = 5;

fn chunks(axis: SplitAxis, ratio: u16, area: Rect) -> [Rect; 2] {
    let dir = match axis {
        SplitAxis::Vertical => Direction::Horizontal,
        SplitAxis::Horizontal => Direction::Vertical,
    };
    let parts = Layout::default()
        .direction(dir)
        .constraints([
            Constraint::Percentage(ratio),
            Constraint::Percentage(100 - ratio),
        ])
        .split(area);
    [parts[0], parts[1]]
}

impl SplitNode {
    fn collect_leaves(&self, out: &mut Vec<SessionId>) {
        match self {
            SplitNode::Leaf(id) => out.push(*id),
            SplitNode::Split { first, second, .. } => {
                first.collect_leaves(out);
                second.collect_leaves(out);
            }
        }
    }

    fn contains(&self, target: SessionId) -> bool {
        match self {
            SplitNode::Leaf(id) => *id == target,
            SplitNode::Split { first, second, .. } => {
                first.contains(target) || second.contains(target)
            }
        }
    }

    fn split_leaf(&mut self, target: SessionId, axis: SplitAxis, new_session: SessionId) -> bool {
        match self {
            SplitNode::Leaf(id) if *id == target => {
                let old = *id;
                *self = SplitNode::Split {
                    axis,
                    ratio: 50,
                    first: Box::new(SplitNode::Leaf(old)),
                    second: Box::new(SplitNode::Leaf(new_session)),
                };
                true
            }
            SplitNode::Leaf(_) => false,
            SplitNode::Split { first, second, .. } => {
                first.split_leaf(target, axis, new_session)
                    || second.split_leaf(target, axis, new_session)
            }
        }
    }

    fn replace_leaf(&mut self, target: SessionId, replacement: SessionId) -> bool {
        match self {
            SplitNode::Leaf(id) if *id == target => {
                *id = replacement;
                true
            }
            SplitNode::Leaf(_) => false,
            SplitNode::Split { first, second, .. } => {
                first.replace_leaf(target, replacement) || second.replace_leaf(target, replacement)
            }
        }
    }

    fn remove_leaf(self, target: SessionId) -> (Option<SplitNode>, bool) {
        match self {
            SplitNode::Leaf(id) if id == target => (None, true),
            SplitNode::Leaf(id) => (Some(SplitNode::Leaf(id)), false),
            SplitNode::Split {
                axis,
                ratio,
                first,
                second,
            } => {
                let (first_res, removed_first) = first.remove_leaf(target);
                if removed_first {
                    return match first_res {
                        Some(f) => (
                            Some(SplitNode::Split {
                                axis,
                                ratio,
                                first: Box::new(f),
                                second,
                            }),
                            true,
                        ),
                        None => (Some(*second), true),
                    };
                }
                let (second_res, removed_second) = second.remove_leaf(target);
                if removed_second {
                    let first_node = first_res.expect("first was untouched");
                    return match second_res {
                        Some(s) => (
                            Some(SplitNode::Split {
                                axis,
                                ratio,
                                first: Box::new(first_node),
                                second: Box::new(s),
                            }),
                            true,
                        ),
                        None => (Some(first_node), true),
                    };
                }
                (
                    Some(SplitNode::Split {
                        axis,
                        ratio,
                        first: Box::new(first_res.expect("first untouched")),
                        second: Box::new(second_res.expect("second untouched")),
                    }),
                    false,
                )
            }
        }
    }

    fn layout_rects(&self, area: Rect, out: &mut Vec<(SessionId, Rect)>) {
        match self {
            SplitNode::Leaf(id) => out.push((*id, area)),
            SplitNode::Split {
                axis,
                ratio,
                first,
                second,
            } => {
                let [a, b] = chunks(*axis, *ratio, area);
                first.layout_rects(a, out);
                second.layout_rects(b, out);
            }
        }
    }

    /// Move the separator of the nearest split along `axis` above `target`, so that
    /// `target` grows or shrinks. `None`: target not here. `Some(false)`: no such split yet.
    fn resize(&mut self, target: SessionId, axis: SplitAxis, grow: bool) -> Option<bool> {
        match self {
            SplitNode::Leaf(id) => (*id == target).then_some(false),
            SplitNode::Split {
                axis: own,
                ratio,
                first,
                second,
            } => {
                let (done, in_first) = match first.resize(target, axis, grow) {
                    Some(done) => (done, true),
                    None => (second.resize(target, axis, grow)?, false),
                };
                if done || *own != axis {
                    return Some(done);
                }
                *ratio = if grow == in_first {
                    ratio.saturating_add(RATIO_STEP)
                } else {
                    ratio.saturating_sub(RATIO_STEP)
                }
                .clamp(MIN_RATIO, MAX_RATIO);
                Some(true)
            }
        }
    }

    fn equalize(&mut self) {
        if let SplitNode::Split {
            ratio,
            first,
            second,
            ..
        } = self
        {
            *ratio = 50;
            first.equalize();
            second.equalize();
        }
    }

    /// Path (`false` = first, `true` = second) to the split whose separator is at `col,row`.
    fn border_at(&self, area: Rect, col: u16, row: u16, path: &mut Vec<bool>) -> bool {
        let SplitNode::Split {
            axis,
            ratio,
            first,
            second,
        } = self
        else {
            return false;
        };
        let [a, b] = chunks(*axis, *ratio, area);
        let inside = |r: Rect| r.contains(ratatui::layout::Position::new(col, row));
        if !inside(area) {
            return false;
        }
        // Each pane draws its own frame: the separator is the two touching border lines.
        let on_border = match axis {
            SplitAxis::Vertical => col + 1 == a.right() || col == b.x,
            SplitAxis::Horizontal => row + 1 == a.bottom() || row == b.y,
        };
        if on_border {
            return true;
        }
        let (child, rect, side) = if inside(a) {
            (first, a, false)
        } else {
            (second, b, true)
        };
        path.push(side);
        if child.border_at(rect, col, row, path) {
            return true;
        }
        path.pop();
        false
    }

    /// Put the separator of the split at `path` under `col,row`.
    fn drag_border(&mut self, path: &[bool], area: Rect, col: u16, row: u16) {
        let SplitNode::Split {
            axis,
            ratio,
            first,
            second,
        } = self
        else {
            return;
        };
        let [a, b] = chunks(*axis, *ratio, area);
        match path.split_first() {
            Some((false, rest)) => first.drag_border(rest, a, col, row),
            Some((true, rest)) => second.drag_border(rest, b, col, row),
            None => {
                let (pos, start, len) = match axis {
                    SplitAxis::Vertical => (col, area.x, area.width),
                    SplitAxis::Horizontal => (row, area.y, area.height),
                };
                let share = u32::from(pos.saturating_sub(start) + 1) * 100 / u32::from(len.max(1));
                *ratio = (share as u16).clamp(MIN_RATIO, MAX_RATIO);
            }
        }
    }
}

/// Manages visible panes, focused pane, and single-pane zoom state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PaneLayout {
    root: Option<SplitNode>,
    focused: Option<SessionId>,
    zoomed: bool,
}

impl PaneLayout {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn single(session: SessionId) -> Self {
        Self {
            root: Some(SplitNode::Leaf(session)),
            focused: Some(session),
            zoomed: false,
        }
    }

    pub fn focused(&self) -> Option<SessionId> {
        self.focused
    }

    pub fn root(&self) -> Option<&SplitNode> {
        self.root.as_ref()
    }

    /// Reconstruct a `PaneLayout` from persisted parts, clamping split ratios and reconciling
    /// `focused` and `zoomed` invariants (#646).
    pub fn from_parts(
        mut root: Option<SplitNode>,
        focused: Option<SessionId>,
        zoomed: bool,
    ) -> Self {
        fn clamp_ratios(node: &mut SplitNode) {
            if let SplitNode::Split {
                ratio,
                first,
                second,
                ..
            } = node
            {
                *ratio = (*ratio).clamp(MIN_RATIO, MAX_RATIO);
                clamp_ratios(first);
                clamp_ratios(second);
            }
        }
        if let Some(ref mut r) = root {
            clamp_ratios(r);
        }
        let mut layout = Self {
            root,
            focused: None,
            zoomed: false,
        };
        let leaves = layout.leaves();
        layout.focused = focused
            .filter(|f| leaves.contains(f))
            .or_else(|| leaves.first().copied());
        layout.zoomed = zoomed && leaves.len() > 1;
        layout
    }

    /// Remove every leaf not present in `live`, collapsing parent splits cleanly without panics
    /// or orphan leaves (#646).
    pub fn retain_sessions(&mut self, live: &BTreeSet<SessionId>) {
        let dead: Vec<SessionId> = self
            .leaves()
            .into_iter()
            .filter(|id| !live.contains(id))
            .collect();
        for sid in dead {
            self.remove_session(sid);
        }
    }

    pub fn is_zoomed(&self) -> bool {
        self.zoomed && self.pane_count() > 1
    }

    pub fn leaves(&self) -> Vec<SessionId> {
        let mut out = Vec::new();
        if let Some(ref root) = self.root {
            root.collect_leaves(&mut out);
        }
        out
    }

    pub fn pane_count(&self) -> usize {
        self.leaves().len()
    }

    pub fn contains(&self, session: SessionId) -> bool {
        self.root.as_ref().is_some_and(|r| r.contains(session))
    }

    /// Split the currently focused pane along `axis` and move focus to `new_session`.
    pub fn split_focused(&mut self, axis: SplitAxis, new_session: SessionId) -> bool {
        if self.contains(new_session) {
            return false;
        }
        let Some(target) = self.focused else {
            *self = Self::single(new_session);
            return true;
        };
        if let Some(ref mut root) = self.root
            && root.split_leaf(target, axis, new_session)
        {
            self.focused = Some(new_session);
            self.zoomed = false;
            return true;
        }
        false
    }

    /// Focus `session` if it is already visible in the split tree; otherwise swap the focused
    /// pane to display `session`.
    pub fn focus_session(&mut self, session: SessionId) {
        if self.contains(session) {
            self.focused = Some(session);
            return;
        }
        if let (Some(target), Some(root)) = (self.focused, self.root.as_mut())
            && root.replace_leaf(target, session)
        {
            self.focused = Some(session);
            return;
        }
        *self = Self::single(session);
    }

    /// Cycle focus to the next pane in tree order. Unzooms so the newly focused pane is visible.
    pub fn focus_next_pane(&mut self) -> Option<SessionId> {
        let leaves = self.leaves();
        if leaves.is_empty() {
            return None;
        }
        if leaves.len() == 1 {
            self.focused = Some(leaves[0]);
            return self.focused;
        }
        let idx = self
            .focused
            .and_then(|f| leaves.iter().position(|&id| id == f))
            .unwrap_or(0);
        let next = leaves[(idx + 1) % leaves.len()];
        self.focused = Some(next);
        self.zoomed = false;
        Some(next)
    }

    /// Toggle zoom on the focused pane. Only takes effect when at least 2 panes exist.
    pub fn toggle_zoom(&mut self) -> bool {
        if self.pane_count() <= 1 {
            self.zoomed = false;
            return false;
        }
        self.zoomed = !self.zoomed;
        self.zoomed
    }

    /// Remove a closed or stopped session from the layout, collapsing its parent split.
    /// Returns the newly focused session (if any remain in the layout).
    pub fn remove_session(&mut self, session: SessionId) -> Option<SessionId> {
        let root = self.root.take()?;
        let (next_root, removed) = root.remove_leaf(session);
        self.root = next_root;
        if !removed {
            return self.focused;
        }
        let leaves = self.leaves();
        if leaves.len() <= 1 {
            self.zoomed = false;
        }
        if self.focused == Some(session) || self.focused.is_none() {
            self.focused = leaves.first().copied();
        }
        self.focused
    }

    /// Grow or shrink the focused pane along `axis`. False when no split on that axis holds it.
    pub fn resize_focused(&mut self, axis: SplitAxis, grow: bool) -> bool {
        match (self.focused, self.root.as_mut()) {
            (Some(target), Some(root)) => root.resize(target, axis, grow) == Some(true),
            _ => false,
        }
    }

    /// Give every split half and half again.
    pub fn equalize(&mut self) {
        if let Some(root) = self.root.as_mut() {
            root.equalize();
        }
    }

    /// The separator under `col,row` inside `area`, as a path for [`PaneLayout::drag_border`].
    pub fn border_at(&self, area: Rect, col: u16, row: u16) -> Option<Vec<bool>> {
        let mut path = Vec::new();
        (!self.is_zoomed()
            && self
                .root
                .as_ref()
                .is_some_and(|r| r.border_at(area, col, row, &mut path)))
        .then_some(path)
    }

    pub fn drag_border(&mut self, path: &[bool], area: Rect, col: u16, row: u16) {
        if let Some(root) = self.root.as_mut() {
            root.drag_border(path, area, col, row);
        }
    }

    /// Compute the exact screen `Rect` for each currently visible pane inside `area`.
    pub fn visible_rects(&self, area: Rect) -> Vec<(SessionId, Rect)> {
        if self.is_zoomed()
            && let Some(focused) = self.focused
        {
            return vec![(focused, area)];
        }
        let mut out = Vec::new();
        if let Some(ref root) = self.root {
            root.layout_rects(area, &mut out);
        }
        out
    }
}

/// Geometry of the native conversations beside the existing shell layout. At small
/// widths the focused pane gets the available cells; focus order stays the same.
pub(crate) fn companion_rects(area: Rect, panes: usize, focused: usize) -> Vec<(usize, Rect)> {
    if panes == 0 {
        return Vec::new();
    }
    if usize::from(area.width) / panes < 48 {
        return vec![(focused, area)];
    }
    let parts = Layout::horizontal(vec![Constraint::Fill(1); panes]).split(area);
    parts.iter().copied().enumerate().collect()
}
