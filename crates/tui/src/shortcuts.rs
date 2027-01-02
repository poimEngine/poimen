//! Canonical shortcut registry and automated zero-collision audit (`10-shortcuts-contract.md`).
//!
//! Enforces `10 §2.1` Scope Precedence, `10 §3` Mandatory Shortcut Coverage, and `10 §4`
//! zero-collision verification across scopes, explicitly preserving `Ctrl+P` for `06.2 Files`.

use std::collections::BTreeMap;

/// Precedence level from `10-shortcuts-contract.md §2.1` (1 = most specific, 7 = global).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ScopeLevel {
    EscapeHatch = 1,
    PtyPassthrough = 2,
    TextInput = 3,
    FocusedItem = 4,
    Overlay = 5,
    Panel = 6,
    Global = 7,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum OverlayScope {
    Palette,
    Attention,
    Changes,
    Files,
    SessionSummary,
    Help,
}

/// UI-region scope in `poimen tui`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Scope {
    EscapeHatch,
    Prefix,
    Nav,
    Leader,
    History,
    Chat,
    Overlay(OverlayScope),
}

impl Scope {
    pub const fn level(self) -> ScopeLevel {
        match self {
            Self::EscapeHatch => ScopeLevel::EscapeHatch,
            Self::Overlay(_) => ScopeLevel::Overlay,
            Self::Prefix | Self::Nav | Self::Leader | Self::History | Self::Chat => {
                ScopeLevel::Panel
            }
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::EscapeHatch => "Escape Hatch (Level 1)",
            Self::Prefix => "Prefix (Ctrl-b)",
            Self::Nav => "Sidebar / NAV",
            Self::Leader => "Leader (<Space>)",
            Self::History => "Pane History",
            Self::Chat => "Main View (:chat)",
            Self::Overlay(OverlayScope::Palette) => "Overlay: Universal Palette",
            Self::Overlay(OverlayScope::Attention) => "Overlay: Attention Inbox",
            Self::Overlay(OverlayScope::Changes) => "Overlay: Changes / Diff (06.1)",
            Self::Overlay(OverlayScope::Files) => "Overlay: Files (06.2)",
            Self::Overlay(OverlayScope::SessionSummary) => "Overlay: Session Summary (05)",
            Self::Overlay(OverlayScope::Help) => "Overlay: Shortcuts Help",
        }
    }

    /// Returns the enclosing scope when scopes nest (`10 §2.1`).
    pub const fn parent(self) -> Option<Self> {
        match self {
            Self::EscapeHatch => None,
            Self::Prefix | Self::Nav | Self::History | Self::Chat | Self::Overlay(_) => {
                Some(Self::EscapeHatch)
            }
            Self::Leader => Some(Self::Nav),
        }
    }
}

/// One registered keyboard binding in `poimen tui`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShortcutEntry {
    pub action_id: &'static str,
    pub scope: Scope,
    pub binding: &'static str,
    /// Required when an inner scope intentionally shadows a binding from its enclosing scope.
    pub shadows: Option<&'static str>,
    /// Tooltip / cheatsheet label (`10 §2` rule 2: `"<Action Name> (<Shortcut>)"`).
    pub tooltip: &'static str,
}

const fn sc(
    action_id: &'static str,
    scope: Scope,
    binding: &'static str,
    shadows: Option<&'static str>,
    tooltip: &'static str,
) -> ShortcutEntry {
    ShortcutEntry {
        action_id,
        scope,
        binding,
        shadows,
        tooltip,
    }
}

/// Canonical TUI shortcut registry audited by `audit_collisions` (`10 §4`).
#[rustfmt::skip]
pub const REGISTRY: &[ShortcutEntry] = &[
    // Level 1 — Escape hatches (never shadowed in any scope, `10 §2.1`)
    sc("pty.escape_to_nav", Scope::EscapeHatch, "Ctrl+\\", None, "Leave PTY focus (Ctrl+\\)"),
    sc("palette.open_hatch", Scope::EscapeHatch, "Ctrl+Shift+P", None, "Universal Palette (Ctrl+Shift+P)"),
    sc("compute_use.emergency_abort", Scope::EscapeHatch, "Ctrl+Shift+Esc", None, "Compute Use Emergency Abort (Ctrl+Shift+Esc)"),

    // Prefix (`Ctrl-b <key>`) — works from both PTY and NAV
    sc("palette.open_prefix", Scope::Prefix, "Space", None, "Universal Palette (Ctrl-b Space)"),
    sc("tab.rename_prefix", Scope::Prefix, "Shift+T", None, "Rename tab (Ctrl-b T)"),
    sc("tab.close_prefix", Scope::Prefix, "Shift+X", None, "Close tab (Ctrl-b X)"),
    sc("workspace.close_prefix", Scope::Prefix, "Shift+D", None, "Close workspace (Ctrl-b D)"),
    sc("session.new_prefix", Scope::Prefix, "n", None, "New session (Ctrl-b n)"),
    sc("app.detach_prefix", Scope::Prefix, "d", None, "Detach from Poimen (Ctrl-b d)"),
    sc("sidebar.toggle_prefix", Scope::Prefix, "b", None, "Toggle Sidebar (Ctrl-b b)"),
    sc("nav.focus_prefix", Scope::Prefix, "Tab", None, "Focus Sidebar NAV (Ctrl-b Tab)"),
    sc("pane.split_vertical_prefix", Scope::Prefix, "v", None, "Split side by side (Ctrl-b v)"),
    sc("pane.split_horizontal_prefix", Scope::Prefix, "s", None, "Split top and bottom (Ctrl-b s)"),
    sc("pane.next_prefix", Scope::Prefix, "o", None, "Next pane (Ctrl-b o)"),
    sc("pane.zoom_prefix", Scope::Prefix, "z", None, "Zoom pane (Ctrl-b z)"),
    sc("config.reload_prefix", Scope::Prefix, "r", None, "Reload configuration (Ctrl-b r)"),
    sc("command.open_prefix", Scope::Prefix, ":", None, "Command line (Ctrl-b :)"),
    sc("tab.new_prefix", Scope::Prefix, "t", None, "New tab (Ctrl-b t)"),
    sc("workspace.new_prefix", Scope::Prefix, "Shift+W", None, "New workspace (Ctrl-b W)"),
    sc("attention.open_prefix", Scope::Prefix, "!", None, "Attention Inbox (Ctrl-b !)"),
    sc("summary.toggle_prefix", Scope::Prefix, "i", None, "Session Summary (Ctrl-b i)"),
    sc("history.enter_prefix", Scope::Prefix, "/", None, "Search terminal history (Ctrl-b /)"),
    sc("pane.readonly_prefix", Scope::Prefix, "l", None, "Toggle Read-Only lock (Ctrl-b l)"),
    sc("pane.resize_wider_prefix", Scope::Prefix, ">", None, "Widen pane (Ctrl-b >)"),
    sc("pane.resize_narrower_prefix", Scope::Prefix, "<", None, "Narrow pane (Ctrl-b <)"),
    sc("pane.resize_taller_prefix", Scope::Prefix, "+", None, "Make pane taller (Ctrl-b +)"),
    sc("pane.resize_shorter_prefix", Scope::Prefix, "-", None, "Make pane shorter (Ctrl-b -)"),
    sc("pane.equalize_prefix", Scope::Prefix, "=", None, "Equalize panes (Ctrl-b =)"),
    sc("app.quit_prefix", Scope::Prefix, "q", None, "Detach from Poimen (Ctrl-b q)"),

    // Sidebar / NAV mode (`10 §3.1`, `10 §3.2`, `02`, `05`)
    sc("palette.open_nav_ctrl_k", Scope::Nav, "Ctrl+K", None, "Universal Palette (Ctrl+K)"),
    sc("palette.open_nav_f1", Scope::Nav, "F1", None, "Universal Palette (F1)"),
    sc("summary.toggle_ctrl_i", Scope::Nav, "Ctrl+I", None, "Session Summary (Ctrl+I)"),
    sc("config.open_nav", Scope::Nav, "Ctrl+,", None, "Configurations & Themes (Ctrl+,)"),
    sc("summary.toggle_nav", Scope::Nav, "i", None, "Session Summary (i)"),
    sc("sidebar.presentation_all", Scope::Nav, "Ctrl+1", None, "Sidebar: All Projects (Ctrl+1)"),
    sc("sidebar.presentation_single", Scope::Nav, "Ctrl+2", None, "Sidebar: Single Project (Ctrl+2)"),
    sc("sidebar.presentation_rail", Scope::Nav, "Ctrl+3", None, "Sidebar: Project Rail (Ctrl+3)"),
    sc("leader.arm", Scope::Nav, "Space", None, "Leader prefix (Space)"),
    sc("command.open_nav", Scope::Nav, ":", None, "Command line (:)"),
    sc("sidebar.filter", Scope::Nav, "/", None, "Filter workspaces and threads (/)"),
    sc("sidebar.settle", Scope::Nav, "s", None, "Settle / Unsettle item (s)"),
    sc("sidebar.snooze", Scope::Nav, "Shift+Z", None, "Snooze / Unsnooze item (Z)"),
    sc("sidebar.cycle_presentation", Scope::Nav, "v", None, "Switch Sidebar View Mode (v)"),
    sc("sidebar.cycle_grouping", Scope::Nav, "g", None, "Switch Sidebar Grouping (g)"),
    sc("sidebar.toggle_hide_settled", Scope::Nav, "f", None, "Toggle Hide Settled (f)"),
    sc("sidebar.toggle_hide_snoozed", Scope::Nav, "Shift+F", None, "Toggle Hide Snoozed (F)"),
    sc("sidebar.cycle_host_filter", Scope::Nav, "Shift+O", None, "Cycle Local/Remote filter (O)"),
    sc("workspace.new_nav", Scope::Nav, "Shift+W", None, "New workspace (W)"),
    sc("roles.open_nav", Scope::Nav, "Shift+R", None, "Roles & Skills Studio (R)"),
    sc("skills.open_nav", Scope::Nav, "Shift+S", None, "Skills view (S)"),
    sc("changes.open_nav", Scope::Nav, "Shift+G", None, "Git Changes / Diff (G)"),
    sc("tasks.open_nav", Scope::Nav, "Shift+T", None, "Tasks & Memory (T)"),
    sc("hosts.open_nav", Scope::Nav, "Shift+M", None, "Remote Machines (M)"),
    sc("network.open_nav", Scope::Nav, "Shift+N", None, "Network / Mesh (N)"),
    sc("patterns.open_nav", Scope::Nav, "Shift+P", None, "Orchestration Patterns (P)"),
    sc("backlog.open_nav", Scope::Nav, "Shift+B", None, "Ops Backlog (B)"),
    sc("runs.open_nav", Scope::Nav, "Shift+U", None, "Runs / Usage (U)"),
    sc("events.open_nav", Scope::Nav, "Shift+E", None, "Events stream (E)"),
    sc("chat.open_nav", Scope::Nav, "Shift+C", None, "Open :chat thread (C)"),
    sc("help.open_nav", Scope::Nav, "?", None, "Keyboard Shortcuts Help (?)"),
    sc("attention.open_nav", Scope::Nav, "!", None, "Global Attention Inbox (!)"),
    sc("tab.prev_nav", Scope::Nav, "[", None, "Previous tab ([)"),
    sc("tab.next_nav", Scope::Nav, "]", None, "Next tab (])"),
    sc("sidebar.collapse", Scope::Nav, "h", None, "Collapse node (h)"),
    sc("sidebar.expand_or_focus", Scope::Nav, "l", None, "Expand or focus node (l)"),
    sc("sidebar.next", Scope::Nav, "j", None, "Next item (j)"),
    sc("sidebar.prev", Scope::Nav, "k", None, "Previous item (k)"),
    sc("sidebar.add", Scope::Nav, "a", None, "Add workspace/tab/pane (a)"),
    sc("sidebar.rename", Scope::Nav, "F2", None, "Rename selected item (F2)"),
    sc("sidebar.close", Scope::Nav, "Delete", None, "Close selected item (Del)"),
    sc("tab.new_nav", Scope::Nav, "t", None, "New tab (t)"),
    sc("sidebar.toggle_nav", Scope::Nav, "b", None, "Toggle Sidebar (b)"),
    sc("pane.zoom_nav", Scope::Nav, "z", None, "Zoom pane (z)"),
    sc("app.detach_nav", Scope::Nav, "d", None, "Detach from Poimen (d)"),
    sc("pty.focus_nav", Scope::Nav, "Enter", None, "Focus active PTY (Enter)"),

    // Leader chords (`<Space> ...`) — nested inside `Scope::Nav`; reused single keys declare `shadows`.
    sc("leader.sidebar", Scope::Leader, "e", None, "Toggle Sidebar (Space e)"),
    sc("leader.summary", Scope::Leader, "i", Some("summary.toggle_nav"), "Session Summary (Space i)"),
    sc("leader.tasks", Scope::Leader, "l", Some("sidebar.expand_or_focus"), "Tasks & Memory (Space l)"),
    sc("leader.hosts", Scope::Leader, "m", None, "Remote Machines (Space m)"),
    sc("leader.patterns", Scope::Leader, "p", None, "Patterns Studio (Space p)"),
    sc("leader.diff", Scope::Leader, "g d", None, "Git Changes / Diff (Space g d)"),
    sc("leader.rename", Scope::Leader, "r r", None, "Rename selected (Space r r)"),
    sc("leader.roles", Scope::Leader, "r l", None, "Browse Roles (Space r l)"),
    sc("leader.skills", Scope::Leader, "s l", None, "Browse Skills (Space s l)"),
    sc("leader.vsplit", Scope::Leader, "w v", None, "Split vertical (Space w v)"),
    sc("leader.hsplit", Scope::Leader, "w s", None, "Split horizontal (Space w s)"),
    sc("leader.next_pane", Scope::Leader, "w w", None, "Next pane (Space w w)"),
    sc("leader.zoom", Scope::Leader, "w z", None, "Zoom pane (Space w z)"),
    sc("leader.attention", Scope::Leader, "a n", None, "Next blocked agent (Space a n)"),
    sc("leader.readonly", Scope::Leader, "a l", None, "Toggle Read-Only lock (Space a l)"),
    sc("leader.reload", Scope::Leader, "c r", None, "Reload config (Space c r)"),

    // Pane History (`FocusMode::History`)
    sc("history.exit", Scope::History, "Esc", None, "Exit history (Esc)"),
    sc("history.visual_char", Scope::History, "v", None, "Visual char select (v)"),
    sc("history.visual_line", Scope::History, "Shift+V", None, "Visual line select (V)"),
    sc("history.search", Scope::History, "/", None, "Search scrollback (/)"),
    sc("history.next_match", Scope::History, "n", None, "Next match (n)"),
    sc("history.prev_match", Scope::History, "Shift+N", None, "Previous match (N)"),
    sc("history.yank", Scope::History, "y", None, "Copy selection (y)"),

    // Secondary / Files (`06.2`, #629) — explicitly reserves `Ctrl+P`!
    sc("files.quick_open", Scope::Overlay(OverlayScope::Files), "Ctrl+P", None, "Quick File Open (Ctrl+P)"),
    sc("files.preview_toggle", Scope::Overlay(OverlayScope::Files), "p", None, "Toggle Markdown preview/raw (p)"),

    // Universal Palette (`OverlayScope::Palette`)
    sc("palette.close", Scope::Overlay(OverlayScope::Palette), "Esc", None, "Close Palette (Esc)"),
    sc("palette.open_selected", Scope::Overlay(OverlayScope::Palette), "Enter", None, "Open selected item (Enter)"),
    sc("palette.clear_query", Scope::Overlay(OverlayScope::Palette), "Ctrl+U", None, "Clear search query (Ctrl+U)"),

    // Global Attention Inbox (`OverlayScope::Attention`)
    sc("attention.open_item", Scope::Overlay(OverlayScope::Attention), "Enter", None, "Jump to item (Enter)"),
    sc("attention.approve", Scope::Overlay(OverlayScope::Attention), "a", None, "Approve / resolve item (a)"),
    sc("attention.reply", Scope::Overlay(OverlayScope::Attention), "r", None, "Reply to item (r)"),
    sc("attention.snooze", Scope::Overlay(OverlayScope::Attention), "s", None, "Snooze item 15m (s)"),
    sc("attention.close", Scope::Overlay(OverlayScope::Attention), "Esc", None, "Close Attention Inbox (Esc)"),

    // Changes / Diff (`06.1`)
    sc("changes.stage_toggle", Scope::Overlay(OverlayScope::Changes), "s", None, "Stage / unstage file (s)"),
    sc("changes.base_cycle", Scope::Overlay(OverlayScope::Changes), "b", None, "Cycle diff base (b)"),
    sc("changes.focus_toggle", Scope::Overlay(OverlayScope::Changes), "Tab", None, "Switch files / diff focus (Tab)"),
    sc("changes.close", Scope::Overlay(OverlayScope::Changes), "Esc", None, "Close Changes (Esc)"),

    // Session Summary (`05`)
    sc("summary.close", Scope::Overlay(OverlayScope::SessionSummary), "Esc", None, "Close Session Summary (Esc)"),
    sc("summary.zoom", Scope::Overlay(OverlayScope::SessionSummary), "z", None, "Zoom Session Summary (z)"),

    // Main View `:chat` (`04`)
    sc("chat.switch_presentation", Scope::Chat, "Tab", None, "Switch Terminal / Chat (Tab)"),
    sc("chat.files", Scope::Chat, "Ctrl+O", None, "Attach / browse files (Ctrl+O)"),
    sc("chat.summary", Scope::Chat, "Ctrl+I", None, "Session Summary (Ctrl+I)"),
    sc("chat.actions", Scope::Chat, "F1", None, "Chat actions (F1)"),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CollisionKind {
    SameScopeDuplicate,
    EscapeHatchHijacked,
    ChordPrefixConflict,
    UndeclaredShadow,
    MissingTooltip,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShortcutCollision {
    pub kind: CollisionKind,
    pub binding: String,
    pub first_action: String,
    pub second_action: String,
    pub scope: Scope,
}

fn norm_binding(raw: &str) -> String {
    raw.split_whitespace()
        .map(|tok| tok.to_ascii_lowercase())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Audit a shortcut registry against all five rules of `10-shortcuts-contract.md §2.1 & §4`.
pub fn audit_collisions(entries: &[ShortcutEntry]) -> Vec<ShortcutCollision> {
    let mut collisions = Vec::new();

    // Index escape-hatch keys first (`10 §2.1`: never bound by any other scope).
    let mut hatches: BTreeMap<String, &'static str> = BTreeMap::new();
    for e in entries {
        if e.tooltip.trim().is_empty() {
            collisions.push(ShortcutCollision {
                kind: CollisionKind::MissingTooltip,
                binding: e.binding.into(),
                first_action: e.action_id.into(),
                second_action: e.action_id.into(),
                scope: e.scope,
            });
        }
        if e.scope == Scope::EscapeHatch {
            let key = norm_binding(e.binding);
            if let Some(prev) = hatches.insert(key.clone(), e.action_id) {
                collisions.push(ShortcutCollision {
                    kind: CollisionKind::SameScopeDuplicate,
                    binding: key,
                    first_action: prev.into(),
                    second_action: e.action_id.into(),
                    scope: Scope::EscapeHatch,
                });
            }
        }
    }

    // Group entries by scope for same-scope duplicate and chord-prefix checks.
    let mut by_scope: BTreeMap<Scope, Vec<&ShortcutEntry>> = BTreeMap::new();
    for e in entries {
        by_scope.entry(e.scope).or_default().push(e);
    }

    for (&scope, list) in &by_scope {
        let mut seen: BTreeMap<String, &'static str> = BTreeMap::new();
        for e in list {
            let key = norm_binding(e.binding);
            // Rule 4: Escape hatch key bound by any non-escape-hatch scope.
            if scope != Scope::EscapeHatch
                && let Some(&hatch_action) = hatches.get(&key)
            {
                collisions.push(ShortcutCollision {
                    kind: CollisionKind::EscapeHatchHijacked,
                    binding: key.clone(),
                    first_action: hatch_action.into(),
                    second_action: e.action_id.into(),
                    scope,
                });
            }
            // Rule 1: Same-scope duplicate binding.
            if scope != Scope::EscapeHatch
                && let Some(prev) = seen.insert(key.clone(), e.action_id)
            {
                collisions.push(ShortcutCollision {
                    kind: CollisionKind::SameScopeDuplicate,
                    binding: key.clone(),
                    first_action: prev.into(),
                    second_action: e.action_id.into(),
                    scope,
                });
            }
        }
        // Rule 5: Chord prefix conflict within the same scope (`"g"` vs `"g d"`).
        for (i, a) in list.iter().enumerate() {
            let ka = norm_binding(a.binding);
            let prefix_a = format!("{ka} ");
            for b in list.iter().skip(i + 1) {
                let kb = norm_binding(b.binding);
                let prefix_b = format!("{kb} ");
                if kb.starts_with(&prefix_a) || ka.starts_with(&prefix_b) {
                    collisions.push(ShortcutCollision {
                        kind: CollisionKind::ChordPrefixConflict,
                        binding: format!("{} / {}", a.binding, b.binding),
                        first_action: a.action_id.into(),
                        second_action: b.action_id.into(),
                        scope,
                    });
                }
            }
        }
        // Rule 3: Nested scope repeating enclosing scope's binding without `shadows`.
        if let Some(parent_scope) = scope.parent()
            && parent_scope != Scope::EscapeHatch
            && let Some(parent_entries) = by_scope.get(&parent_scope)
        {
            for child in list {
                let ck = norm_binding(child.binding);
                for parent in parent_entries {
                    if norm_binding(parent.binding) == ck && child.shadows != Some(parent.action_id)
                    {
                        collisions.push(ShortcutCollision {
                            kind: CollisionKind::UndeclaredShadow,
                            binding: ck.clone(),
                            first_action: parent.action_id.into(),
                            second_action: child.action_id.into(),
                            scope,
                        });
                    }
                }
            }
        }
    }

    collisions
}

/// Render the machine-readable registry as a Markdown Keybinding Table (`10 §4`).
pub fn render_markdown_table(entries: &[ShortcutEntry]) -> String {
    let mut out = String::from(
        "| Action ID | Scope | Level | TUI Binding | Shadows | Tooltip |\n|---|---|---:|---|---|---|\n",
    );
    for e in entries {
        let shadows = e.shadows.unwrap_or("-");
        out.push_str(&format!(
            "| `{}` | {} | {} | `{}` | `{}` | {} |\n",
            e.action_id,
            e.scope.label(),
            e.scope.level() as u8,
            e.binding,
            shadows,
            e.tooltip
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_registry_has_zero_collisions_and_reserves_ctrl_p_for_files() {
        let collisions = audit_collisions(REGISTRY);
        assert!(
            collisions.is_empty(),
            "Shortcut collisions detected:\n{collisions:#?}"
        );

        // `Ctrl+P` MUST stay reserved strictly for `06.2 Files` Quick File Open (#629).
        let ctrl_p: Vec<_> = REGISTRY
            .iter()
            .filter(|e| norm_binding(e.binding) == "ctrl+p")
            .collect();
        assert_eq!(ctrl_p.len(), 1);
        assert_eq!(ctrl_p[0].scope, Scope::Overlay(OverlayScope::Files));
        assert_eq!(ctrl_p[0].action_id, "files.quick_open");

        // `Ctrl+Shift+P` is a Level 1 escape hatch for Universal Palette (`10 §2.1 & §3.1`).
        assert!(REGISTRY.iter().any(|e| {
            e.scope == Scope::EscapeHatch && norm_binding(e.binding) == "ctrl+shift+p"
        }));

        let md = render_markdown_table(REGISTRY);
        assert!(md.contains("palette.open_hatch"));
        assert!(md.contains("files.quick_open"));
    }

    #[test]
    fn audit_catches_duplicates_escape_hatch_hijacks_chord_prefixes_and_undeclared_shadows() {
        let bad = [
            sc(
                "hatch.p",
                Scope::EscapeHatch,
                "Ctrl+Shift+P",
                None,
                "Palette",
            ),
            sc("nav.hijack", Scope::Nav, "Ctrl+Shift+P", None, "Bad hijack"),
            sc("nav.dup1", Scope::Nav, "x", None, "First"),
            sc("nav.dup2", Scope::Nav, "x", None, "Second"),
            sc("leader.chord1", Scope::Leader, "w", None, "Single w"),
            sc("leader.chord2", Scope::Leader, "w v", None, "Chord w v"),
            sc("nav.e", Scope::Nav, "e", None, "Parent e"),
            sc(
                "leader.e_shadow",
                Scope::Leader,
                "e",
                None,
                "Undeclared shadow",
            ),
            sc("nav.notip", Scope::Nav, "y", None, "  "),
        ];
        let found = audit_collisions(&bad);
        assert!(
            found
                .iter()
                .any(|c| c.kind == CollisionKind::EscapeHatchHijacked),
            "{found:#?}"
        );
        assert!(
            found
                .iter()
                .any(|c| c.kind == CollisionKind::SameScopeDuplicate),
            "{found:#?}"
        );
        assert!(
            found
                .iter()
                .any(|c| c.kind == CollisionKind::ChordPrefixConflict),
            "{found:#?}"
        );
        assert!(
            found
                .iter()
                .any(|c| c.kind == CollisionKind::UndeclaredShadow),
            "{found:#?}"
        );
        assert!(
            found
                .iter()
                .any(|c| c.kind == CollisionKind::MissingTooltip),
            "{found:#?}"
        );
    }
}
