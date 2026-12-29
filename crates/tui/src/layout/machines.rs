//! Hosts overview and full, independently navigable network lists.
use super::*;
use crate::network::{PAIRING_SCOPE, Screen, TABS, Tab, ssh};
use crossterm::event::KeyCode;

pub(super) fn draw(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &ViewState,
    palette: &Palette,
    ascii: bool,
    regions: &mut Vec<HitRegion>,
) {
    let bold = Style::default().add_modifier(Modifier::BOLD);
    let selected = if ascii {
        bold.add_modifier(Modifier::REVERSED)
    } else {
        bold.bg(palette.selection_bg).fg(palette.selection_fg)
    };
    let accent = if ascii {
        bold
    } else {
        bold.fg(palette.accent_pty)
    };
    let view = &state.network;
    let mut lines = Vec::new();
    let mut header = vec![Span::raw(" ")];
    let mut x = area.x + 1;
    let labels = [
        "Hosts".to_string(),
        "Network".into(),
        format!("Peers {}", state.fleet.rows.len()),
        format!("Requests {}", state.pending.len()),
        format!("Clients {}", view.clients.len()),
        "Settings".into(),
        "SSH".into(),
    ];
    for (tab, label) in TABS.into_iter().zip(labels) {
        let label = format!("[{label}]");
        let width = label.len() as u16;
        if x + width > area.right() {
            break;
        }
        let style = if view.tab == tab {
            selected
        } else if tab == Tab::Requests && !state.pending.is_empty() {
            accent
        } else {
            Style::default()
        };
        header.push(Span::styled(label, style));
        header.push(Span::raw(" "));
        if matches!(view.screen, Screen::Menu) {
            regions.push(HitRegion {
                rect: Rect::new(x, area.y, width, 1),
                action: HitAction::NetworkTab(tab),
            });
        }
        x += width + 1;
    }
    lines.push(Line::from(header));
    let width = area.width as usize;
    let bottom = area.height.saturating_sub(2) as usize;
    let row = state.overlay_selected;
    let mut hint = "Tab section | Up/Down or j/k | Enter select | Esc close".to_string();
    let mut note = view.note.clone();
    if view.restart && note.is_empty() && matches!(view.screen, Screen::Menu) {
        note = "Saved. Restart the daemon to apply network settings.".into();
    }
    let mut list_row =
        |lines: &mut Vec<Line<'static>>, index: usize, text: String, action: HitAction| {
            let style = if index == row {
                selected
            } else {
                Style::default()
            };
            regions.push(HitRegion {
                rect: Rect::new(area.x, area.y + lines.len() as u16, area.width, 1),
                action,
            });
            let mark = if index == row { ">" } else { " " };
            lines.push(Line::styled(format!("{mark} {text}"), style));
        };
    match &view.screen {
        Screen::Menu => {
            if area.height >= 14 {
                lines.push(Line::default());
            }
            match view.tab {
                Tab::Hosts => {
                    // Reserve space before slicing the WireGuard list, even with hundreds of hosts.
                    let waiting = !state.pending.is_empty();
                    let preview = if state.fleet.rows.is_empty() {
                        3
                    } else {
                        3 + state.fleet.rows.len().min(5)
                    };
                    let room = bottom
                        .saturating_sub(lines.len() + 1 + preview + if waiting { 3 } else { 0 })
                        .max(1);
                    lines.push(Line::styled(
                        "  MACHINE      ROLE   WG ADDRESS       IFACE  PRESENCE   ACTION",
                        bold,
                    ));
                    for (i, _, m) in visible_rows(&state.machine_rows, row, room as u16) {
                        let text = format!(
                            "{:<12} {:<6} {:<16} {:<6} {:<10} {}",
                            truncate_chars(&m.name, 12),
                            truncate_chars(&m.role, 6),
                            truncate_chars(&m.address, 16),
                            truncate_chars(m.wireguard_iface.as_deref().unwrap_or("-"), 6),
                            m.presence.badge(),
                            if m.is_local { "[Local]" } else { "[Attach]" }
                        );
                        list_row(&mut lines, i, text, HitAction::AttachMachineIndex(i));
                    }
                    if let Some(first) = state.pending.first() {
                        lines.push(Line::styled(
                            " WAITING TO JOIN - verify ID and code independently",
                            accent,
                        ));
                        lines.push(Line::from(format!(
                            "> {}  {}  {}s ago",
                            first.code,
                            truncate_id(&first.member),
                            first.age_secs
                        )));
                        lines.push(Line::styled(
                            " a review first | d deny first | Requests to select another",
                            bold,
                        ));
                    }
                    lines.push(Line::default());
                    let sidebar = if state.remote_tree.hidden {
                        "OFF"
                    } else {
                        "ON"
                    };
                    lines.push(Line::styled(
                        format!(" NETWORK (poimen mesh)  |  N options  |  m: peers in sidebar are {sidebar}"),
                        accent,
                    ));
                    if state.fleet.rows.is_empty() {
                        lines.push(Line::from(format!(
                            " {}",
                            state
                                .fleet
                                .note
                                .as_deref()
                                .filter(|n| n.len() < width)
                                .unwrap_or(if view.status.is_empty() {
                                    "Choose Network to create or join."
                                } else {
                                    &view.status
                                })
                        )));
                    } else {
                        lines.push(Line::styled(FLEET_HEADER, bold));
                        let room = bottom.saturating_sub(lines.len());
                        for peer in state.fleet.rows.iter().take(room) {
                            lines.push(Line::from(format!("  {}", fleet_row(peer))));
                        }
                        if room < state.fleet.rows.len() && note.is_empty() {
                            note =
                                format!("Open Peers for all {} machines.", state.fleet.rows.len());
                        }
                    }
                    hint = format!(
                        "Tab section | j/k {}/{} | Enter attach | Esc close",
                        (row + 1).min(state.machine_rows.len()),
                        state.machine_rows.len()
                    );
                }
                Tab::Network | Tab::Settings => {
                    let settings = view.tab == Tab::Settings;
                    let title = if settings {
                        " Connection settings  |  User config.toml".into()
                    } else {
                        let status = if view.status.is_empty() {
                            "Checking network..."
                        } else {
                            &view.status
                        };
                        format!(" {}  |  {}", truncate_chars(&state.host_label, 20), status)
                    };
                    lines.push(Line::styled(title, accent));
                    if area.height >= 14 {
                        lines.push(Line::default());
                    }
                    for (i, _, item) in
                        visible_rows(view.items(), row, bottom.saturating_sub(lines.len()) as u16)
                    {
                        if !settings && bottom >= 16 && *item == crate::network::Item::Id {
                            lines.push(Line::default());
                        }
                        let text = format!(
                            "{:<18} {}",
                            item.label(),
                            truncate_chars(&item.detail(state), width.saturating_sub(21))
                        );
                        list_row(&mut lines, i, text, HitAction::NetworkRow(i));
                        if let Some(reason) = item.unavailable(view) {
                            if i == row {
                                note = reason.into();
                            } else if let Some(line) = lines.last_mut() {
                                line.style = Style::default().add_modifier(Modifier::DIM);
                            }
                        }
                    }
                    if !settings && !state.pending.is_empty() {
                        if lines.len() + 1 < bottom {
                            lines.push(Line::default());
                        }
                        lines.push(Line::styled(
                            format!(
                                "  {} waiting to join. Review codes in Requests.",
                                state.pending.len()
                            ),
                            accent,
                        ));
                    }
                    if !settings
                        && note.is_empty()
                        && let Some(item) = view.items().get(row)
                    {
                        note = match item {
                            crate::network::Item::Pair => {
                                "Verify the ID and code independently before you approve.".into()
                            }
                            crate::network::Item::Invite => {
                                "The invited ID can join without a second approval.".into()
                            }
                            crate::network::Item::Join => {
                                "Joining does not grant access to terminals.".into()
                            }
                            _ => String::new(),
                        };
                    }
                    if settings && let Some(item) = view.items().get(row) {
                        lines.push(Line::default());
                        lines.push(Line::from(format!("  {}", item.hint())));
                        lines.push(Line::from("  Changes take effect after a daemon restart."));
                    }
                }
                Tab::Requests => {
                    lines.push(Line::styled(
                        " WAITING TO JOIN - verify ID and code via an independent channel",
                        accent,
                    ));
                    if let Some(request) = state.pending.get(row) {
                        let room = bottom.saturating_sub(lines.len() + PAIRING_SCOPE.len() + 2);
                        for (i, _, p) in visible_rows(&state.pending, row, room as u16) {
                            list_row(
                                &mut lines,
                                i,
                                format!(
                                    "{:<12} {}  {}s ago",
                                    p.code,
                                    truncate_id(&p.member),
                                    p.age_secs
                                ),
                                HitAction::NetworkRow(i),
                            );
                        }
                        lines.push(Line::styled(format!(" ID  {}", request.member), bold));
                        lines.push(Line::styled(
                            format!(
                                " Code {}  |  Approval spends this one-use invitation.",
                                request.code
                            ),
                            accent,
                        ));
                        lines.extend(
                            PAIRING_SCOPE
                                .iter()
                                .map(|line| Line::from(format!(" {line}"))),
                        );
                        if state.pending_confirm.as_ref() == Some(&request.selector()) {
                            note = format!("Approve {} for the ID above?", request.code);
                            hint = "y approve | n cancel | Esc back".into();
                        } else {
                            hint = format!(
                                "Tab section | j/k {}/{} | Enter review | d deny | Esc close",
                                row + 1,
                                state.pending.len()
                            );
                            if note.is_empty() {
                                note = "Press a or Enter to review before approving.".into();
                            }
                        }
                    } else {
                        lines.push(Line::from(
                            " No requests. Use Network > Pair a machine to invite one.",
                        ));
                    }
                }
                Tab::Ssh => {
                    lines.push(Line::styled("  SSH terminal", accent));
                    lines.push(Line::from(
                        "  Choose a destination and review it before connecting.",
                    ));
                    lines.push(Line::default());
                    let targets: Vec<_> = ssh::rows(state).collect();
                    for (i, _, target) in
                        visible_rows(&targets, row, bottom.saturating_sub(lines.len()) as u16)
                    {
                        let text = match target {
                            ssh::Row::New => {
                                "[+ New connection]  user@host:port or SSH alias".into()
                            }
                            ssh::Row::Host(m) => format!(
                                "Host     {:<16} {}",
                                truncate_chars(&m.name, 16),
                                target.form().input
                            ),
                            ssh::Row::Peer(p) => format!(
                                "Network  {:<16} {}  via Poimen",
                                truncate_id(&p.id),
                                p.state
                            ),
                        };
                        list_row(&mut lines, i, text, HitAction::NetworkRow(i));
                    }
                    if note.is_empty() {
                        note = "SSH uses your system client. No remote Poimen required for hosts."
                            .into();
                    }
                    hint = format!(
                        "Tab section | j/k {}/{} | Enter review | Esc close",
                        row + 1,
                        targets.len()
                    );
                }
                Tab::Clients => {
                    lines.push(Line::styled(CLIENT_HEADER, bold));
                    if view.clients.is_empty() {
                        let why = match view.clients_note.is_empty() {
                            true => "No clients. Invite one with poimen client invite.",
                            false => view.clients_note.as_str(),
                        };
                        lines.push(Line::from(format!(" {why}")));
                    } else {
                        let now = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map_or(0, |d| d.as_millis() as u64);
                        for (i, _, grant) in visible_rows(
                            &view.clients,
                            row,
                            bottom.saturating_sub(lines.len()) as u16,
                        ) {
                            let text = client_row(grant, now, width.saturating_sub(2));
                            list_row(&mut lines, i, text, HitAction::NetworkRow(i));
                        }
                        hint = format!(
                            "Tab section | j/k {}/{} | Enter ID | x revoke | Esc close",
                            row + 1,
                            view.clients.len()
                        );
                    }
                }
                Tab::Peers => {
                    lines.push(Line::styled(FLEET_HEADER, bold));
                    if state.fleet.rows.is_empty() {
                        lines.push(Line::from(format!(" {}", view.status)));
                        lines.push(Line::from(
                            " No peers to show. Open Network to pair a machine.",
                        ));
                    } else {
                        for (i, _, peer) in visible_rows(
                            &state.fleet.rows,
                            row,
                            bottom.saturating_sub(lines.len()) as u16,
                        ) {
                            list_row(&mut lines, i, fleet_row(peer), HitAction::NetworkRow(i));
                        }
                        hint = format!(
                            "Tab section | j/k {}/{} | Enter ID | s SSH | x remove | Esc close",
                            row + 1,
                            state.fleet.rows.len()
                        );
                    }
                }
            }
        }
        Screen::Ssh(form) => {
            lines.push(Line::default());
            if let Some(peer) = &form.peer {
                lines.push(Line::styled(" SSH over Poimen", accent));
                lines.push(Line::from(format!(" {peer}")));
                lines.push(Line::from(
                    " The remote machine must allow SSH from this one.",
                ));
                lines.push(Line::default());
                lines.push(Line::styled(" Username (blank for default)", bold));
            } else {
                lines.push(Line::styled(" Direct SSH", accent));
                lines.push(Line::from(
                    " Use an SSH alias, user@host:port or user@[IPv6]:port.",
                ));
                lines.push(Line::default());
                lines.push(Line::styled(" Destination", bold));
            }
            for line in wrap(&format!("{}_", form.input), width.saturating_sub(4).max(1)) {
                lines.push(Line::styled(format!(" > {line}"), selected));
            }
            lines.push(Line::default());
            lines.push(Line::from(
                " Uses your SSH config, keys and agent. Check the host key.",
            ));
            lines.push(Line::from(
                " Type exit in the remote shell to return to Poimen.",
            ));
            hint = "Enter connect | Ctrl-u clear | Esc back".into();
        }
        Screen::Edit(item, value) => {
            lines.push(Line::default());
            lines.push(Line::styled(format!(" {}", item.label()), accent));
            lines.push(Line::from(format!(" {}", item.hint())));
            if *item == crate::network::Item::Invite {
                lines.push(Line::from(
                    " Verify this ID. It can join without a second approval.",
                ));
            }
            lines.push(Line::default());
            let text = if *item == crate::network::Item::Join && !value.is_empty() {
                format!("[invitation hidden, {} characters]", value.chars().count())
            } else {
                value
                    .chars()
                    .skip(
                        value
                            .chars()
                            .count()
                            .saturating_sub(width.saturating_sub(5)),
                    )
                    .collect()
            };
            lines.push(Line::styled(format!(" > {text}_"), selected));
            if *item == crate::network::Item::Invite {
                lines.extend(
                    PAIRING_SCOPE
                        .iter()
                        .map(|line| Line::from(format!(" {line}"))),
                );
            }
            hint = "Enter submit | Ctrl-u clear | Esc cancel".into();
        }
        Screen::Switch(on) => {
            let action = if *on { "Enable" } else { "Disable" };
            lines.push(Line::default());
            lines.push(Line::styled(
                format!(" {action} the network link on this machine?"),
                bold,
            ));
            lines.push(Line::from(
                " Saves to config.toml. Restart the daemon to apply.",
            ));
            hint = "y confirm | n cancel | Esc back".into();
        }
        Screen::Remove(member) => {
            lines.push(Line::default());
            lines.push(Line::styled(
                " Permanently remove this machine from the network?",
                bold,
            ));
            lines.push(Line::from(format!(" {member}")));
            hint = "y remove | n cancel | Esc back".into();
        }
        Screen::Revoke(grant) => {
            lines.push(Line::default());
            lines.push(Line::styled(" Take this client's access back now?", bold));
            lines.push(Line::from(format!(" {}", grant.endpoint)));
            lines.push(Line::from(format!(
                " Workspace {}. Its connections and terminals close at once.",
                grant.workspace
            )));
            hint = "y revoke | n cancel | Esc back".into();
        }
        Screen::Busy(message) => {
            lines.push(Line::default());
            lines.push(Line::styled(format!(" {message}"), bold));
            hint = "Esc hide | Operation continues in the background".into();
        }
        Screen::Report {
            title,
            text,
            copy,
            scroll,
        } => {
            lines.push(Line::styled(format!(" {title}"), accent));
            if *copy && text.starts_with("poimen-invite-1:") {
                lines.push(Line::from(
                    " Paste in Join network on the other machine. Esc hides this invitation.",
                ));
            }
            let room = bottom.saturating_sub(lines.len());
            let rows = wrap(text, width.saturating_sub(2).max(1));
            let start = (*scroll).min(rows.len().saturating_sub(room));
            lines.extend(
                rows.iter()
                    .skip(start)
                    .take(room)
                    .map(|s| Line::from(format!(" {s}"))),
            );
            let copy_hint = if *copy { "c copy | " } else { "" };
            hint = format!(
                "{copy_hint}j/k scroll {}-{} of {} | Esc back",
                start + 1,
                (start + room).min(rows.len()),
                rows.len()
            );
        }
    }
    lines.truncate(bottom);
    lines.resize(bottom, Line::default());
    lines.push(Line::styled(
        format!(" {}", truncate_chars(&note, width.saturating_sub(1))),
        bold,
    ));
    // Mirror the visible footer keys for mouse users. Never offer an invisible action.
    let mut x = area.x + 1;
    for label in hint.split(" | ") {
        let w = label.len() as u16;
        if x + w > area.right() {
            break;
        }
        let key = match label.split_whitespace().next() {
            Some("Tab") => Some(KeyCode::Tab),
            Some("Enter") => Some(KeyCode::Enter),
            Some("Esc") => Some(KeyCode::Esc),
            Some("Ctrl-u") => None,
            Some(s) if s.len() == 1 => s.chars().next().map(KeyCode::Char),
            _ => None,
        };
        if let Some(key) = key {
            regions.push(HitRegion {
                rect: Rect::new(x, area.bottom() - 1, w, 1),
                action: HitAction::NetworkKey(key),
            });
        }
        x += w + 3;
    }
    lines.push(Line::styled(format!(" {hint}"), accent));
    frame.render_widget(Paragraph::new(lines), area);
}

fn wrap(text: &str, width: usize) -> Vec<String> {
    text.lines()
        .flat_map(|line| {
            line.chars()
                .collect::<Vec<_>>()
                .chunks(width)
                .map(|c| c.iter().collect())
                .collect::<Vec<_>>()
        })
        .collect()
}

const FLEET_HEADER: &str = "  MACHINE      STATE      VIA        RTT    AGE SESS     FREE";

const CLIENT_HEADER: &str = "  CLIENT       SPACE  STATE    LEFT    RIGHTS";

/// One client in at most `width` columns: who, where, its state, how long the grant still holds
/// and what it may do.
fn client_row(g: &poimen_protocol::clients::Grant, now: u64, width: usize) -> String {
    use poimen_protocol::clients::State;
    let (state, left) = match g.state {
        State::Active => ("active", g.expires_ms.saturating_sub(now)),
        State::Pending => ("invited", g.expires_ms.saturating_sub(now)),
        State::Expired => ("expired", 0),
        State::Revoked => ("revoked", 0),
    };
    let left = match left {
        0 => "-".to_string(),
        ms => format!("{}m{:02}s", ms / 60_000, ms / 1000 % 60),
    };
    let rights: Vec<_> = g
        .rights
        .iter()
        .map(|r| {
            serde_json::to_value(r)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
        })
        .map(Option::unwrap_or_default)
        .collect();
    let line = format!(
        "{:<12} {:<6} {:<8} {:<7} {}",
        truncate_id(&g.endpoint),
        truncate_chars(&g.workspace, 6),
        state,
        left,
        rights.join(",")
    );
    truncate_chars(&line, width)
}

fn truncate_id(id: &str) -> String {
    id.chars().take(12).collect()
}

fn fleet_row(r: &poimen_protocol::FleetRowInfo) -> String {
    let presence = match r.state.as_str() {
        "online" => MachinePresence::Online,
        "offline" => MachinePresence::Offline,
        _ => MachinePresence::Unknown,
    };
    let dash = || "-".to_string();
    format!(
        "{:<12} {:<10} {:<7} {:>6} {:>6} {:>4} {:>8}",
        truncate_id(&r.id),
        presence.badge(),
        r.transport.as_deref().unwrap_or("-"),
        r.rtt_ms.map_or_else(dash, |v| format!("{v}ms")),
        r.age_secs.map_or_else(dash, |v| format!("{v}s")),
        r.sessions.map_or_else(dash, |v| v.to_string()),
        r.mem_available_mib
            .map_or_else(dash, |m| format!("{:.1}G", m as f64 / 1024.0))
    )
}
