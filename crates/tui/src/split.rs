//! Pure binary split-tree layout engine with pane focus cycling and zoom.

use poimen_domain::session::SessionId;
use ratatui::layout::{Constraint, Direction, Layout, Rect};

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
        first: Box<SplitNode>,
        second: Box<SplitNode>,
    },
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
                first,
                second,
            } => {
                let (first_res, removed_first) = first.remove_leaf(target);
                if removed_first {
                    return match first_res {
                        Some(f) => (
                            Some(SplitNode::Split {
                                axis,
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
                first,
                second,
            } => {
                let dir = match axis {
                    SplitAxis::Vertical => Direction::Horizontal,
                    SplitAxis::Horizontal => Direction::Vertical,
                };
                let chunks = Layout::default()
                    .direction(dir)
                    .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
                    .split(area);
                first.layout_rects(chunks[0], out);
                second.layout_rects(chunks[1], out);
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
