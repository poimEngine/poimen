//! The chat on the whole screen. Everything of its own is ASCII, except the
//! line above the message.
use super::text::{clean, fit, line, rows, width};
use super::*;
use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::{Clear, Paragraph};

/// Rows of the message on the screen, at most.
const COMPOSER: usize = 6;
const HELP: &[&str] = &[
    "Conversations    j/k move   Enter open   n new   Esc close",
    "  F6            focus the next chat or shell",
    "  F7 / F8       detach the focused pane / reopen the last detached pane",
    "  F9            accounts: t opens threads, x reviews a context transfer",
    "",
    "Reading          F1 or : search thread actions",
    "  Tab            switch Terminal / Chat",
    "  /              find a turn and jump to it",
    "  i              write a message        Ctrl-O   attach or complete @file",
    "  a              review a request       y copy   R quote and reply",
    "  j/k PgUp PgDn  move                   g/G      start/end",
    "  Enter          fold or unfold a tool, result or thought",
    "  Q              manage the queue       M        permissions",
    "  U              usage and cost         L        usage limit",
    "  d              changes, restore or undo at this turn",
    "  f              fork from this turn    r        rename thread",
    "  X              close the agent        Esc      back to list",
    "",
    "Writing          Enter send or review   Esc      keep draft",
    "  Alt-Enter      new line               Ctrl-U   clear text",
    "  Ctrl-T         correct a running turn without attachments",
    "",
    "Ctrl-C stops the turn outside pickers. Ctrl-\\ returns to navigation.",
    "Press any key to go back.",
];

/// The name of a mode and what it allows.
pub(super) fn level(mode: PermissionMode) -> (&'static str, &'static str) {
    match mode {
        PermissionMode::Deny => ("read-only", "reads and plans, changes nothing"),
        PermissionMode::Ask => ("ask", "asks before each action"),
        PermissionMode::Edit => ("edit", "edits files, asks before the rest"),
        PermissionMode::Full => ("full access", "does everything without asking"),
    }
}

/// The mode of the next turn, and the one of this turn if it is another.
fn allowed(access: &ThreadAccess) -> String {
    let next = match (access.mode, &access.native) {
        (Some(mode), _) => level(mode).0.into(),
        (None, Some(native)) => line(native),
        (None, None) if access.problem.is_some() => "no mode".into(),
        (None, None) => return String::new(),
    };
    match &access.current {
        Some(now) if access.native.as_ref() != Some(now) => {
            format!("{next} next, now {}", line(now))
        }
        _ => next,
    }
}

fn state(info: &ThreadInfo) -> &str {
    match &*info.phase {
        "idle" => "ready",
        "cancel_pending" => "stopping",
        other => other,
    }
}

/// The rows of an item.
pub(super) fn item(item: &Item, columns: usize, presentation: Presentation) -> Vec<String> {
    use ItemKind::*;
    let ending = match item.ending {
        None => " ...",
        Some(Ending::Done) => "",
        Some(Ending::Failed) => " (failed)",
        Some(Ending::Cancelled) => " (stopped)",
    };
    let label = match item.kind {
        None => return vec![format!("-- The turn ended{ending} --"), String::new()],
        Some(UserMessage) if item.id.starts_with("steer:") => "You, during the turn",
        Some(UserMessage) => "You",
        Some(AgentMessage) => "Agent",
        Some(ReasoningSummary) => "Thought",
        Some(ToolCall) => "Tool",
        Some(ToolResult) => "Result",
        Some(Plan) => "Plan",
        Some(Request) => "Asks",
        Some(Error) => "Error",
        Some(Notice) => "Poimen",
    };
    let text = item.text.trim_end_matches('\n');
    if item.folds() || matches!(item.kind, Some(Request | Error)) {
        let first = format!("{label}: {}", text.lines().next().unwrap_or_default());
        let more = text.lines().count().saturating_sub(1);
        let room = columns.saturating_sub(4 + ending.len());
        let folds = item.folds() && (more > 0 || width(&first) > room);
        if !folds || !item.open {
            let mark = if folds { "[+] " } else { "    " };
            let count = match more {
                0 => String::new(),
                1 => " (+1 line)".into(),
                n => format!(" (+{n} lines)"),
            };
            if folds {
                let first = fit(&first, room.saturating_sub(count.len()));
                return vec![format!("{mark}{first}{count}{ending}")];
            }
            let all = format!("{label}: {text}{ending}");
            let all = rows(&all, columns.saturating_sub(4).max(1))
                .into_iter()
                .map(|r| format!("{mark}{}", &all[r]));
            return all.collect();
        }
        let mut out = vec![format!("[-] {label}{ending}")];
        let inside = rows(text, columns.saturating_sub(4).max(1));
        out.extend(inside.into_iter().map(|r| format!("    {}", &text[r])));
        return out;
    }
    let (heading, indent) = match presentation {
        Presentation::Terminal => (format!("{label}{ending}"), ""),
        Presentation::Chat => (format!("  {label}{ending}  ----------------"), "  | "),
    };
    let mut out = vec![heading];
    let inside = rows(text, columns.saturating_sub(indent.len()).max(1)).into_iter();
    out.extend(inside.map(|r| format!("{indent}{}", &text[r])));
    out.push(String::new());
    out
}

pub(crate) fn draw(
    frame: &mut Frame<'_>,
    area: Rect,
    chat: &mut Chat,
    ascii: bool,
    accent: Color,
    focused: bool,
) {
    chat.mouse_hits.clear();
    frame.render_widget(Clear, area);
    if area.width < 20 || area.height < 6 {
        frame.render_widget(Paragraph::new("Too small"), area);
        return;
    }
    let strong = match ascii {
        true => Style::default().add_modifier(Modifier::BOLD),
        false => Style::default().fg(accent).add_modifier(Modifier::BOLD),
    };
    let bar = Style::default().add_modifier(Modifier::REVERSED);
    let columns = area.width as usize;
    let row = |at: u16| Rect::new(area.x, area.y + at, area.width, 1);
    let padded = |text: String| {
        let text = fit(&text, columns);
        let rest = columns - width(&text);
        Line::from(text + &" ".repeat(rest)).style(bar)
    };
    frame.render_widget(Paragraph::new(padded(header(chat))), row(0));
    if chat.talk.as_ref().is_some_and(|t| {
        t.panel.is_none()
            && matches!(t.mode, Mode::Read | Mode::Write)
            && t.editing.is_none()
            && t.handoff.is_none()
    }) {
        chat.mouse_hits.push((
            Rect::new(area.x, area.y, 22u16.min(area.width), 1),
            ChatHit::TogglePresentation,
        ));
    }
    let hint = match (&chat.offline, chat.note.is_empty()) {
        (Some(_), _) => " The daemon does not answer. Trying again".into(),
        (None, _) if chat.help => " Press any key to return".into(),
        (None, false) => format!(" {}", line(&chat.note)),
        (None, true) => hint(chat),
    };
    frame.render_widget(Paragraph::new(padded(hint)), row(area.height - 1));
    let body = Rect::new(area.x, area.y + 1, area.width, area.height - 2);
    chat.size = (columns, body.height as usize);
    if let Some(review) = &chat.transfer {
        transfer_view(frame, body, review, focused);
        return;
    }
    if chat.help {
        let help = HELP.iter().map(|l| Line::from(*l));
        frame.render_widget(Paragraph::new(help.collect::<Vec<_>>()), body);
        return;
    }
    let mut hits = Vec::new();
    let Some(talk) = &mut chat.talk else {
        frame.render_widget(Paragraph::new(list(chat, body, &mut hits)), body);
        chat.mouse_hits.extend(hits);
        return;
    };
    let files = chat.files.get(&talk.thread).map_or(&[][..], Vec::as_slice);
    if let Some(panel) = &mut talk.panel {
        panel.render(frame, body, files, talk.info.as_ref(), strong);
        return;
    }
    match talk.mode {
        Mode::Vendor(at) => {
            let mut lines = vec![Line::from("Who answers? It stays with the conversation.")];
            lines.push(Line::default());
            lines.extend(chat.vendors.iter().enumerate().map(|(n, name)| {
                let name = fit(&line(name), columns - 2);
                pick(
                    format!("{} {name}", if n == at { ">" } else { " " }),
                    n == at,
                )
            }));
            let first = (at + 3).saturating_sub(body.height as usize) as u16;
            frame.render_widget(Paragraph::new(lines).scroll((first, 0)), body);
        }
        Mode::Answer { .. } => card(frame, talk, body, strong, &mut hits),
        Mode::Queue { at, .. } => queue(frame, talk, at, body, strong),
        Mode::Access(at) => access(frame, talk, at, body, strong),
        Mode::Usage { ref mut top } => {
            let title = "Usage, as the provider reported it";
            let mut out = vec![Line::from(title).style(strong)];
            match &talk.usage {
                Some((usage, when)) => {
                    let mut lines = Vec::new();
                    for text in usage_lines(usage) {
                        let text = line(&text);
                        for range in rows(&text, columns) {
                            lines.push(Line::from(text[range].to_owned()));
                        }
                    }
                    let page = usage_page(chat.size.1);
                    let count = lines.len();
                    // A shorter report or a taller terminal can move the last page up.
                    *top = (*top).min(count.saturating_sub(page));
                    if count > page {
                        let range = format!("{}-{}/{count}", *top + 1, *top + page);
                        out[0] = Line::from(format!("Usage  {range}  |  as reported by provider"))
                            .style(strong);
                    }
                    let age = when.elapsed().as_secs();
                    out.push(Line::from(format!(
                        "Read {age} s ago. Unknown means it was not reported."
                    )));
                    out.extend(lines.into_iter().skip(*top).take(page));
                }
                None => out.push(Line::from("This daemon does not report usage yet.")),
            }
            frame.render_widget(Paragraph::new(out), body);
        }
        Mode::Turn { turn, top } => {
            let lines = turn_lines(talk, turn, columns, ascii);
            let page = usage_page(chat.size.1);
            // A shorter diff or a taller terminal can move the last page up.
            let top = top.min(lines.len().saturating_sub(page));
            talk.mode = Mode::Turn { turn, top };
            let mut out = vec![Line::from(fit(&turn_title(talk, turn), columns)).style(strong)];
            out.push(Line::from(edges(talk, turn)));
            out.extend(lines.into_iter().skip(top).take(page));
            frame.render_widget(Paragraph::new(out), body);
        }
        Mode::Restore {
            ref plan,
            ref mut top,
            ..
        } => {
            let lines = restore_lines(plan, columns);
            let page = usage_page(chat.size.1);
            *top = (*top).min(lines.len().saturating_sub(page));
            let title = match plan.edge {
                RestoreEdge::Start => {
                    format!("Restore the files to before turn {}", short(plan.source))
                }
                RestoreEdge::End => {
                    format!("Restore the files to after turn {}", short(plan.source))
                }
                RestoreEdge::Undo => "Undo the last restore".into(),
            };
            let mut out = vec![Line::from(fit(&title, columns)).style(strong)];
            out.push(Line::from(
                "Your current files are saved first, so u undoes it.",
            ));
            out.extend(lines.into_iter().skip(*top).take(page));
            frame.render_widget(Paragraph::new(out), body);
        }
        Mode::Limit => {
            let mut out = vec![Line::from("Usage limit").style(strong), Line::default()];
            let text = talk.limit().map(limit_lines).unwrap_or_default();
            let now = talk.info.as_ref().and_then(|i| i.vendor.as_ref());
            let more = match chat.vendors.iter().any(|v| Some(v) != now) {
                false => "No other agent can chat here to go on instead.",
                true => "p go on with another provider: you review what it gets first",
            };
            let open = talk.info.as_ref().is_some_and(|i| i.agent);
            let closes = match open {
                true => "Choosing another provider closes the agent of this one first.",
                false => "",
            };
            for text in text.iter().map(String::as_str).chain(["", more, closes]) {
                for range in rows(text, columns.max(1)) {
                    out.push(Line::from(text[range].to_owned()));
                }
            }
            frame.render_widget(Paragraph::new(out), body);
        }
        Mode::Switch(at) => {
            let now = talk.info.as_ref().and_then(|i| i.vendor.as_ref());
            let others = chat.vendors.iter().filter(|v| Some(*v) != now);
            let mut lines = vec![Line::from("Who goes on? It gets only what you review.")];
            if talk.info.as_ref().is_some_and(|i| i.agent) {
                lines.push(Line::from(
                    "Enter closes the agent of this one first. That cancels a scheduled go on.",
                ));
            }
            lines.push(Line::default());
            lines.extend(others.enumerate().map(|(n, name)| {
                let name = fit(&line(name), columns - 2);
                pick(
                    format!("{} {name}", if n == at { ">" } else { " " }),
                    n == at,
                )
            }));
            frame.render_widget(Paragraph::new(lines), body);
        }
        Mode::Handoff { top } => {
            let Some(handoff) = &talk.handoff else { return };
            let plan = &handoff.plan;
            let title = format!(
                "Switch from {} to {}, mode {}",
                line(&plan.from),
                line(&plan.vendor),
                line(&plan.mode)
            );
            let mut lines = vec![];
            let warning = line(&plan.warning);
            for text in [warning.as_str(), "", "It gets exactly this:"] {
                for range in rows(text, columns.max(1)) {
                    lines.push(Line::from(text[range].to_owned()));
                }
            }
            let context = clean(&handoff.draft.text);
            for range in rows(&context, columns.saturating_sub(2).max(1)) {
                lines.push(Line::from(format!("  {}", &context[range])));
            }
            let page = usage_page(chat.size.1);
            let top = top.min(lines.len().saturating_sub(page));
            talk.mode = Mode::Handoff { top };
            let mut out = vec![Line::from(fit(&title, columns)).style(strong)];
            out.extend(lines.into_iter().skip(top).take(page));
            frame.render_widget(Paragraph::new(out), body);
        }
        Mode::Read | Mode::Write => {
            let draft = match (&talk.editing, &talk.handoff) {
                (Some((_, draft)), _) | (None, Some(Handoff { draft, .. })) => draft.clone(),
                (None, None) => chat.drafts.entry(talk.thread).or_default().clone(),
            };
            let composer = Composer {
                draft: &draft,
                files,
                sending: chat.sending.get(&talk.thread),
            };
            conversation(
                frame, talk, composer, body, ascii, strong, focused, &mut hits,
            );
        }
    }
    chat.mouse_hits.extend(hits);
}

fn pick(text: String, selected: bool) -> Line<'static> {
    let style = match selected {
        true => Style::default().add_modifier(Modifier::REVERSED),
        false => Style::default(),
    };
    Line::from(text).style(style)
}

fn header(chat: &Chat) -> String {
    if let Some(review) = &chat.transfer {
        return format!(
            " Transfer to {} on {}",
            line(&review.account.id),
            line(&chat.host)
        );
    }
    let Some(talk) = &chat.talk else {
        return match &chat.account {
            Some(account) => format!(" Threads for {} on {}", line(&account.id), line(&chat.host)),
            None => format!(" Chat {} on {}", chat.workspace, line(&chat.host)),
        };
    };
    let segment = match talk.presentation {
        Presentation::Terminal => "[Terminal]  Chat ",
        Presentation::Chat => " Terminal  [Chat]",
    };
    let switch = if talk.panel.is_none()
        && matches!(talk.mode, Mode::Read | Mode::Write)
        && talk.editing.is_none()
        && talk.handoff.is_none()
    {
        " Tab"
    } else {
        ""
    };
    let mut out = format!(" {segment}{switch} | {}", line(&chat.workspace));
    let Some(info) = &talk.info else {
        return out + " | loading";
    };
    let vendor = info.vendor.as_ref().or(talk.vendor.as_ref());
    out += &format!(" | {}", state(info));
    // The account goes with the vendor, also before the first message (#474).
    let account = info
        .account
        .as_ref()
        .or(talk.access.as_ref().and_then(|a| a.account.as_ref()));
    if let Some(vendor) = vendor {
        out += &format!(" | {}", line(vendor));
        if let Some(a) = account {
            out += &format!("@{}", line(a.alias.as_deref().unwrap_or("unlinked")));
        }
    }
    if let Some(Ok(native)) = &talk.native {
        use poimen_protocol::v2::native::Billing;
        out += match native.billing {
            Billing::Subscription => " (subscription)",
            Billing::ApiKey => " (API key)",
            Billing::Cloud => " (cloud)",
            Billing::Unknown => " (unknown billing)",
        };
    }
    let allowed = talk.access.as_ref().map(allowed).unwrap_or_default();
    if !allowed.is_empty() {
        out += &format!(" | {allowed}");
    }
    if talk.limit().is_some() {
        out += " | usage limit";
    }
    if info.queued > 0 {
        let paused = if info.paused { ", paused" } else { "" };
        out += &format!(" | queue {}{paused}", info.queued);
    }
    out + &format!(" | {} | {}", title(info), line(&chat.host))
}

fn title(info: &ThreadInfo) -> String {
    match line(&info.title) {
        title if title.trim().is_empty() => format!("({})", short(info.thread)),
        title => title,
    }
}

/// The end of a UID, because UIDs from the same moment start alike.
pub(super) fn short(id: Uuid) -> String {
    let id = id.to_string();
    id[id.len() - 8..].into()
}

fn hint(chat: &Chat) -> String {
    if chat.transfer.is_some() {
        return " Ctrl-S accept summary | Esc cancel".into();
    }
    let Some(talk) = &chat.talk else {
        return " j/k move | Enter open | n new | ? help | Esc close".into();
    };
    if let Some(panel) = &talk.panel {
        return panel.hint().into();
    }
    let info = talk.info.as_ref();
    let working = info.is_some_and(|i| i.phase != "idle");
    let corrects = info.is_some_and(|i| i.steering);
    let text = match talk.mode {
        Mode::Read | Mode::Write if talk.loading_turn() => {
            "Loading conversation... | Wait for the turn to appear before pressing Ctrl-C"
        }
        Mode::Read if talk.limit().is_some() => {
            "Stopped by a usage limit: L limit | i write | d diff | ? help | Esc back"
        }
        Mode::Read if talk.source.is_some() => "B open source thread | i write | ? help | Esc back",
        Mode::Read => "F1 actions | / turns | i write | a answer | d diff | ? help | Esc back",
        Mode::Write if talk.handoff.is_some() => {
            "Changing what the other provider gets: Esc review it | Enter new line"
        }
        Mode::Write if talk.editing.is_some() => {
            "Changing a waiting message: Enter save | Alt-Enter new line | Esc leave it"
        }
        Mode::Write
            if chat
                .files
                .get(&talk.thread)
                .is_some_and(|files| !files.is_empty()) =>
        {
            "Enter review files | Ctrl-O manage | Alt-Enter new line | Esc read"
        }
        Mode::Write if working && corrects => {
            "Enter queue | F1 actions | Ctrl-T correct now | Ctrl-C stop | Esc read"
        }
        Mode::Write if working => {
            "Enter queue | F1 actions | Ctrl-O attach | Ctrl-C stop | Esc read"
        }
        Mode::Write => "Enter send | F1 actions | Ctrl-O attach | Alt-Enter new line | Esc read",
        Mode::Queue {
            remove: Some(_), ..
        } => "Remove this message for good? y yes | n no",
        Mode::Queue { .. } => "j/k move | e change | d remove | r go on | Esc back",
        Mode::Answer { .. } if talk.form.is_some() => {
            "Tab/arrows move | Space mark | Enter next | PgUp/PgDn read | Esc not now"
        }
        Mode::Access(_) => "j/k move | Enter use it from the next turn on | Esc back",
        Mode::Usage { .. } => "Esc back | j/k or arrows scroll | PgUp/PgDn page | g/G first/last",
        Mode::Turn { .. } => "r before it | R after it | u undo | f fork | j/k scroll | Esc back",
        Mode::Restore { .. } => "y restore | n no | j/k read the list",
        Mode::Limit => "c go on by itself | p another provider | Esc back",
        Mode::Switch(_) => "j/k move | Enter see what it gets | Esc back",
        Mode::Handoff { .. } => "y send | e edit | j/k read | Esc keep this provider",
        Mode::Vendor(_) => "j/k move | Enter choose | Esc later",
        Mode::Answer { choice: None, .. } => {
            "1-9 or Tab choose | x reject | j/k read | Esc not now"
        }
        Mode::Answer { .. } => "Enter confirm | 1-9, x change | j/k read | Esc not now",
    };
    format!(" {text}")
}

/// What to do when no agent on this machine speaks ACP.
const SETUP: &[&str] = &[
    "No agent can chat yet. Install an ACP adapter:",
    "",
    "  npm install -g --prefix ~/.local @agentclientprotocol/codex-acp",
    "  npm install -g --prefix ~/.local @agentclientprotocol/claude-agent-acp",
    "",
    "Codex uses the account of `codex login`.",
    "Claude needs ANTHROPIC_API_KEY where the daemon starts.",
    "Then open :chat again.",
];

fn list(chat: &Chat, body: Rect, hits: &mut Vec<(Rect, ChatHit)>) -> Vec<Line<'static>> {
    let Some(all) = &chat.threads else {
        return vec![Line::from("Loading")];
    };
    if chat.vendors.is_empty() && all.is_empty() {
        let width = body.width as usize;
        return SETUP.iter().map(|l| Line::from(fit(l, width))).collect();
    }
    if all.is_empty() {
        return vec![
            Line::from("No conversations in this workspace."),
            Line::from("Press n to start one."),
        ];
    }
    let now = all.iter().position(|t| Some(t.thread) == chat.selected);
    let height = body.height as usize;
    let first = now.unwrap_or(0).saturating_sub(height.saturating_sub(1));
    let shown = all.iter().enumerate().skip(first).take(height);
    let lines = shown.enumerate().map(|(row_idx, (at, info))| {
        hits.push((
            Rect::new(body.x, body.y.saturating_add(row_idx as u16), body.width, 1),
            ChatHit::SelectThread(info.thread),
        ));
        let selected = Some(at) == now;
        let limit = info.limit.as_ref();
        let limited = limit.is_some_and(|l| matches!(&*l.state, "waiting" | "scheduled"));
        let state = match info.requests {
            0 if limited => "[limit]".into(),
            0 => format!("[{}]", state(info)),
            _ => "[asks you]".into(),
        };
        let vendor = info
            .vendor
            .as_deref()
            .map(|v| crate::workspace_tree::canonical_provider_name(&line(v)))
            .unwrap_or_default();
        let vendor = fit(&vendor, 14);
        let vendor_tag = if vendor.is_empty() {
            String::new()
        } else {
            format!(" ({vendor})")
        };
        // Contract `00` Rules 9 & 10: thread identity + product provider on the left, status trailing on the right.
        let lead = format!("{} ", if selected { ">" } else { " " });
        let trailing = format!(" {state}");
        let left_room = (body.width as usize).saturating_sub(lead.len() + width(&trailing));
        let title_room = left_room.saturating_sub(width(&vendor_tag));
        let title = fit(&title(info), title_room);
        let left = format!("{lead}{title}{vendor_tag}");
        let gap = " ".repeat((body.width as usize).saturating_sub(width(&left) + width(&trailing)));
        pick(format!("{left}{gap}{trailing}"), selected)
    });
    lines.collect()
}

struct Composer<'a> {
    draft: &'a Draft,
    files: &'a [Attachment],
    sending: Option<&'a String>,
}

#[allow(clippy::too_many_arguments)]
fn conversation(
    frame: &mut Frame<'_>,
    talk: &mut Talk,
    composer: Composer<'_>,
    body: Rect,
    ascii: bool,
    strong: Style,
    focused: bool,
    hits: &mut Vec<(Rect, ChatHit)>,
) {
    let columns = body.width as usize;
    let Composer {
        draft,
        files,
        sending,
    } = composer;
    let writing = talk.mode == Mode::Write;
    let prompt = talk.prompt();
    let inner = columns.saturating_sub(prompt.len()).max(1);
    let written = rows(&draft.text, inner);
    let (cursor, column) = draft.place(inner);
    let tall = match (writing, draft.text.is_empty()) {
        (false, true) => 0,
        _ => written.len().min(COMPOSER),
    };
    // What waits for the user is always in sight.
    let mut notes = vec![];
    if let Some(first) = talk.requests.first() {
        let more = match talk.requests.len() {
            1 => String::new(),
            n => format!(" (1 of {n})"),
        };
        let key = if writing { "Esc, then a" } else { "a" };
        let end = format!("{more} | {key} to answer");
        let ask = format!("! The agent asks: {}", line(first.ask.title()));
        let room = columns.saturating_sub(end.len());
        notes.push(Line::from(fit(&ask, room) + &end).style(strong));
    }
    if let Some(queue) = talk.queue.as_ref().filter(|q| q.paused) {
        let key = if writing { "Esc, then Q" } else { "Q" };
        let waiting = talk
            .info
            .as_ref()
            .map_or(queue.messages.len(), |i| i.queued as usize);
        let text = format!("The queue is paused with {waiting} | {key} to see it and go on");
        notes.push(Line::from(fit(&text, columns)).style(strong));
    }
    if let Some(why) = talk.access.as_ref().and_then(|a| a.problem.as_ref()) {
        let key = if writing { "Esc, then M" } else { "M" };
        let text = format!("No message can be sent ({}) | {key} to see why", line(why));
        notes.push(Line::from(fit(&text, columns)).style(strong));
    }
    if !files.is_empty() && talk.editing.is_none() && talk.handoff.is_none() {
        let msg = format!(
            "{} attached | Ctrl-O manage | Enter review | {}",
            files.len(),
            files[0].name
        );
        notes.push(Line::from(fit(&msg, columns)).style(strong));
    }
    if let Some(text) = sending {
        notes.push(Line::from(fit(
            &format!("Sending: {}", line(text)),
            columns,
        )));
    }
    let below = notes.len() + tall + usize::from(tall > 0);
    let height = (body.height as usize).saturating_sub(below);
    let part = |at: usize, rows: usize| {
        let at = (at as u16).min(body.height);
        let rows = (rows as u16).min(body.height - at);
        Rect::new(body.x, body.y + at, body.width, rows)
    };
    let has_request_note = !talk.requests.is_empty();
    let text = transcript(talk, columns, height, strong, body, hits);
    frame.render_widget(Paragraph::new(text), part(0, height));
    let count = notes.len();
    let notes_rect = part(height, count);
    if has_request_note && notes_rect.height > 0 {
        hits.push((
            Rect::new(notes_rect.x, notes_rect.y, notes_rect.width, 1),
            ChatHit::OpenRequest,
        ));
    }
    frame.render_widget(Paragraph::new(notes), notes_rect);
    if tall == 0 {
        if talk.mode == Mode::Read && body.height > 0 {
            hits.push((
                Rect::new(body.x, body.y + body.height - 1, body.width, 1),
                ChatHit::FocusComposer,
            ));
        }
        return;
    }
    let edge = if ascii { "-" } else { "\u{2500}" };
    let at = height + count;
    frame.render_widget(Paragraph::new(edge.repeat(columns)), part(at, 1));
    let composer_rect = part(at + 1, tall);
    if composer_rect.height > 0 {
        hits.push((composer_rect, ChatHit::FocusComposer));
    }
    let first = (cursor + 1).saturating_sub(tall);
    let shown = written.into_iter().skip(first).take(tall);
    let shown: Vec<_> = shown
        .map(|r| {
            let prefix = if r.start == 0 {
                prompt
            } else {
                &" ".repeat(prompt.len())
            };
            Line::from(format!("{prefix}{}", &draft.text[r]))
        })
        .collect();
    frame.render_widget(Paragraph::new(shown), part(at + 1, tall));
    if writing && focused {
        let x = (column + prompt.len()).min(columns - 1) as u16;
        let y = part(at + 1 + cursor - first, 1).y;
        frame.set_cursor_position(Position::new(body.x + x, y));
    }
}

fn transcript(
    talk: &mut Talk,
    columns: usize,
    height: usize,
    strong: Style,
    body: Rect,
    hits: &mut Vec<(Rect, ChatHit)>,
) -> Vec<Line<'static>> {
    talk.lay_out(columns);
    let total: usize = talk.items.iter().map(|i| i.rows.len()).sum();
    if total == 0 {
        let text = match &talk.info {
            None => "Loading",
            Some(_) => "Nothing here yet. Press i and write.",
        };
        return vec![Line::from(text)];
    }
    let cursor = talk.spot.map(|(item, row)| {
        let before = talk.items[..item].iter();
        before.map(|i| i.rows.len()).sum::<usize>() + row
    });
    let last = total.saturating_sub(height);
    let first = cursor.map_or(last, |c| c.saturating_sub(height / 2).min(last));
    let mut out = vec![];
    let mut at = 0;
    for (item_idx, item) in talk.items.iter().enumerate() {
        if at + item.rows.len() <= first {
            at += item.rows.len();
            continue;
        }
        let start_y = out.len();
        for (row, text) in item.rows.iter().enumerate() {
            if at >= first && out.len() < height {
                let style = match () {
                    _ if Some(at) == cursor => Style::default().add_modifier(Modifier::REVERSED),
                    _ if row == 0 && !item.folds() => strong,
                    _ => Style::default(),
                };
                // An empty row would hide the cursor.
                let text = if text.is_empty() { " " } else { text };
                out.push(Line::from(text.to_owned()).style(style));
            }
            at += 1;
        }
        let rows_drawn = out.len().saturating_sub(start_y);
        if rows_drawn > 0 {
            hits.push((
                Rect::new(
                    body.x,
                    body.y.saturating_add(start_y as u16),
                    body.width,
                    rows_drawn as u16,
                ),
                ChatHit::ClickItem(item_idx),
            ));
        }
        if out.len() >= height {
            break;
        }
    }
    if first == 0 && talk.cut && !out.is_empty() {
        let id = talk.thread;
        let text = format!("-- Older text: poimen thread read {id} --");
        out[0] = Line::from(fit(&text, columns)).style(strong);
    }
    out
}

/// What the agent may do, who limits it and what that does not cover.
fn access(frame: &mut Frame<'_>, talk: &Talk, at: usize, body: Rect, strong: Style) {
    let columns = body.width as usize;
    let mut out = vec![Line::from("What can the agent do without asking you?").style(strong)];
    let Some(access) = &talk.access else {
        out.push(Line::from("Loading"));
        frame.render_widget(Paragraph::new(out), body);
        return;
    };
    out.push(Line::default());
    for (n, mode) in access.available.iter().enumerate() {
        let (name, what) = level(*mode);
        let mark = if n == at { ">" } else { " " };
        let now = if Some(*mode) == access.mode { "*" } else { " " };
        let text = format!("{mark} {now} {name:<12} {what}");
        out.push(pick(fit(&text, columns), n == at));
    }
    let mut say = |text: String| {
        out.push(Line::default());
        let all = rows(&text, columns).into_iter();
        out.extend(all.map(|r| Line::from(text[r].to_owned())));
    };
    if access.available.is_empty() {
        say(match (&access.vendor, &access.native) {
            (None, _) => "Choose first who answers: press Esc and then i.".into(),
            (_, Some(native)) => format!(
                "This agent always uses its mode {}. To choose, give it acp_modes in config.toml.",
                line(native)
            ),
            _ => {
                "This agent has no mode that is allowed here. See acp_modes in config.toml.".into()
            }
        });
    }
    let ceiling = level(access.ceiling).0;
    match (&*access.limited_by, &access.role) {
        ("role", Some(role)) => say(format!(
            "The role {} of this conversation allows {ceiling} at most.",
            line(role)
        )),
        ("machine", _) => say(format!("Your configuration allows {ceiling} at most.")),
        _ => {}
    }
    if let Some(now) = access.current.as_ref()
        && talk.info.as_ref().is_some_and(|i| i.phase != "idle")
    {
        say(format!(
            "A change starts with the next turn. This one goes on in {}: Ctrl-C stops it.",
            line(now)
        ));
    }
    say("A mode does not isolate your files.".into());
    say("The agent applies it to its own tools, together with its own settings.".into());
    frame.render_widget(Paragraph::new(out), body);
}

/// The messages that wait. The selected one is whole.
fn queue(frame: &mut Frame<'_>, talk: &Talk, at: usize, body: Rect, strong: Style) {
    let Some(queue) = &talk.queue else { return };
    let columns = body.width as usize;
    let at = at.min(queue.messages.len().saturating_sub(1));
    let state = if queue.paused {
        "paused"
    } else {
        "after this turn"
    };
    let mut out = vec![Line::from(format!("Waiting, {state}")).style(strong)];
    let mut start = 0;
    for (n, message) in queue.messages.iter().enumerate() {
        let text = clean(&message.text);
        if n != at {
            out.push(Line::from(format!("  {}", fit(&line(&text), columns - 2))));
            continue;
        }
        start = out.len();
        for (row, range) in rows(&text, columns - 2).into_iter().enumerate() {
            let mark = if row == 0 { ">" } else { " " };
            out.push(pick(format!("{mark} {}", &text[range]), true));
        }
    }
    if queue.next.is_some() {
        let text = format!("-- More: poimen thread queue list {} --", talk.thread);
        out.push(Line::from(fit(&text, columns)));
    }
    let first = (start + 1).saturating_sub(body.height as usize / 2);
    let shown: Vec<_> = out.into_iter().skip(first).collect();
    frame.render_widget(Paragraph::new(shown), body);
}

/// A request with all its words, and what the user can answer.
fn card(
    frame: &mut Frame<'_>,
    talk: &mut Talk,
    body: Rect,
    strong: Style,
    hits: &mut Vec<(Rect, ChatHit)>,
) {
    let columns = body.width as usize;
    let Mode::Answer {
        request,
        choice,
        top,
    } = &mut talk.mode
    else {
        return;
    };
    let Some(asked) = talk.requests.iter().find(|r| r.request == *request) else {
        return;
    };
    let wrapped = |text: &str, style: Style| {
        let all = rows(text, columns).into_iter();
        let all = all.map(|r| Line::from(text[r].to_owned()).style(style));
        all.collect::<Vec<_>>()
    };
    let plain = Style::default();
    let mut answers = vec![];
    let mut text;
    match &asked.ask {
        Ask::Permission {
            title,
            detail,
            omitted,
            options,
        } => {
            text = wrapped(
                &format!("The agent asks for permission: {}", clean(title)),
                strong,
            );
            text.push(Line::default());
            text.extend(wrapped(&clean(detail), plain));
            if *omitted > 0 {
                let words = format!("{omitted} bytes are missing here. Reject it if you doubt.");
                text.extend(wrapped(&words, strong));
            }
            for (at, option) in options.iter().enumerate() {
                let note = match option.kind {
                    ChoiceKind::AllowAlways => " (the agent may remember it, even later)",
                    ChoiceKind::RejectAlways => " (the agent may remember it)",
                    _ => "",
                };
                // From the tenth on, only Tab reaches them.
                let key = if at < 9 { at + 1 } else { 0 };
                let key = if key == 0 {
                    "-".into()
                } else {
                    key.to_string()
                };
                let name = format!("{key} {}{note}", line(&option.name));
                answers.push((
                    name,
                    *choice == Some(Choice::Option(at)),
                    Choice::Option(at),
                ));
            }
        }
        Ask::Question { message, .. } => {
            text = wrapped("The agent has a question", strong);
            text.push(Line::default());
            text.extend(wrapped(&clean(message), plain));
            text.push(Line::default());
            if let Some((_, form)) = talk.form.as_mut().filter(|(id, _)| id == request) {
                let (all, cursor) = form.rows(columns);
                let cursor = text.len() + cursor;
                let bold = plain.add_modifier(Modifier::BOLD);
                text.extend(
                    all.into_iter().map(|(row, label)| {
                        Line::from(row).style(if label { bold } else { plain })
                    }),
                );
                text[cursor].style = plain.add_modifier(Modifier::REVERSED);
                let height = body.height as usize;
                if std::mem::take(&mut form.moved) {
                    *top = (*top).clamp((cursor + 1).saturating_sub(height), cursor);
                }
                *top = (*top).min(text.len().saturating_sub(height));
                let shown: Vec<_> = text.into_iter().skip(*top).collect();
                frame.render_widget(Paragraph::new(shown), body);
                return;
            }
            let id = talk.thread;
            let how = format!("Answer it with: poimen thread answer {id} {request} --form JSON");
            text.extend(wrapped(&how, plain));
        }
    }
    let reject = *choice == Some(Choice::Reject);
    answers.push(("x Reject, only this time".into(), reject, Choice::Reject));
    let mut below: Vec<(Line<'static>, Choice)> = vec![];
    let mut chosen = 0;
    for (name, selected, ans_choice) in answers {
        let style = match selected {
            true => plain.add_modifier(Modifier::REVERSED),
            false => plain,
        };
        let mark = if selected { "> " } else { "  " };
        for l in wrapped(&format!("{mark}{name}"), style) {
            below.push((l, ans_choice));
        }
        if selected {
            chosen = below.len();
        }
    }
    let height = body.height as usize;
    let options = below.len().min(height / 2);
    let above = height - options - 1;
    *top = (*top).min(text.len().saturating_sub(above));
    let left = text.len().saturating_sub(*top + above);
    let edge = match left {
        0 => "-".repeat(columns),
        n => fit(&format!("-- {n} more lines: j or PgDn --"), columns),
    };
    let skip = chosen.saturating_sub(options);
    let mut out: Vec<_> = text.into_iter().skip(*top).take(above).collect();
    out.resize(above, Line::default());
    out.push(Line::from(edge).style(strong));
    let opt_start_y = body.y.saturating_add(out.len() as u16);
    for (row_idx, (line_item, ans_choice)) in below.into_iter().skip(skip).take(options).enumerate()
    {
        hits.push((
            Rect::new(
                body.x,
                opt_start_y.saturating_add(row_idx as u16),
                body.width,
                1,
            ),
            ChatHit::SelectAnswer(ans_choice),
        ));
        out.push(line_item);
    }
    frame.render_widget(Paragraph::new(out), body);
}

fn turn_title(talk: &Talk, turn: Uuid) -> String {
    let n = talk.items.iter().map(|i| i.turn);
    let mut seen = Vec::new();
    for t in n {
        if seen.last() != Some(&t) {
            seen.push(t);
        }
    }
    match seen.iter().position(|t| *t == turn) {
        Some(at) => format!("Turn {} ({}) and what it changed", at + 1, short(turn)),
        None => format!("Turn {} and what it changed", short(turn)),
    }
}

/// Whether each side of the turn can be restored.
fn edges(talk: &Talk, turn: Uuid) -> String {
    let side = |edge| match (&talk.checkpoints, talk.point(turn, edge)) {
        (None, _) => "loading".into(),
        (Some(_), None) => "none".into(),
        (Some(_), Some(p)) => match &p.detail {
            Some(detail) => format!("{} ({})", line(&p.state), line(detail)),
            None => line(&p.state),
        },
    };
    format!(
        "Checkpoints  before: {}  after: {}",
        side("start"),
        side("end")
    )
}

/// The diff in its own colours. Nothing in it is obeyed.
fn turn_lines(talk: &Talk, turn: Uuid, columns: usize, ascii: bool) -> Vec<Line<'static>> {
    let diff = match &talk.diff {
        None => return vec![Line::from("Loading the changes of this turn...")],
        Some(Err(why)) => return vec![Line::from(format!("No diff: {}", line(why)))],
        Some(Ok(diff)) if diff.turn == turn => diff,
        Some(Ok(_)) => return vec![Line::from("Loading the changes of this turn...")],
    };
    let mut out = vec![];
    if diff.cut {
        out.push(Line::from(
            "[patch cut] The whole one: poimen thread diff THREAD TURN",
        ));
    }
    if diff.stat.trim().is_empty() && diff.patch.trim().is_empty() {
        out.push(Line::from("The files did not change during this turn."));
        return out;
    }
    for text in diff.stat.lines().chain([""]).chain(diff.patch.lines()) {
        let text = line(text);
        let colour = match text.as_bytes().first() {
            _ if ascii => None,
            _ if text.starts_with("+++") || text.starts_with("---") => None,
            Some(b'+') => Some(Color::Green),
            Some(b'-') => Some(Color::Red),
            Some(b'@') => Some(Color::Cyan),
            _ => None,
        };
        let style = colour.map_or_else(Style::default, |c| Style::default().fg(c));
        for range in rows(&text, columns.max(1)) {
            out.push(Line::from(text[range].to_owned()).style(style));
        }
    }
    out
}

fn restore_lines(plan: &RestorePlan, columns: usize) -> Vec<Line<'static>> {
    let mut out = vec![Line::default()];
    let groups = [
        ("Write  ", &plan.write),
        ("Remove ", &plan.remove),
        ("Staged ", &plan.staged),
        ("Kept   ", &plan.skipped),
    ];
    if plan.write.is_empty() && plan.remove.is_empty() {
        out.push(Line::from("No file would change."));
    }
    for (label, paths) in groups {
        for path in paths {
            out.push(Line::from(fit(&format!("{label}{}", line(path)), columns)));
        }
    }
    if !plan.staged.is_empty() {
        out.push(Line::from(
            "Staged: what Git had staged for these files is replaced too.",
        ));
    }
    if !plan.skipped.is_empty() {
        out.push(Line::from(
            "Kept: too big, ignored, not a plain file, or changed since.",
        ));
    }
    out.push(Line::default());
    let warning = line(&plan.warning);
    for range in rows(&warning, columns.max(1)) {
        out.push(Line::from(warning[range].to_owned()));
    }
    out
}

/// The limit, when it ends and what can be done.
fn limit_lines(limit: &ThreadLimit) -> Vec<String> {
    let mut out = vec!["The agent stopped at its usage limit.".to_string()];
    let now = now_ms();
    if limit.resets_at_ms.is_some_and(|at| at <= now) {
        out.push("The provider said it ended. Write when you want it to go on.".into());
        return out;
    }
    let left = limit.resets_at_ms.map(|at| {
        let minutes = (at - now) / 60_000;
        match (minutes / 60, minutes % 60) {
            (0, 0) => "less than a minute".to_string(),
            (0, m) => format!("{m} min"),
            (h, m) => format!("{h} h {m} min"),
        }
    });
    match (&*limit.state, left) {
        ("scheduled", Some(left)) => {
            out.push(format!("It goes on by itself in {left}, once."));
            out.push("Sending a message, Ctrl-C or closing it cancels that.".into());
        }
        ("scheduled", None) => out.push("It goes on by itself when the limit ends, once.".into()),
        (_, Some(left)) => {
            out.push(format!("The limit ends in {left}, as the provider said."));
            out.push("c go on by itself then, once. Nothing goes on without it.".into());
        }
        (_, None) => {
            out.push("The provider did not say when it ends.".into());
            out.push("Write when you want it to go on.".into());
        }
    }
    if let Some(message) = &limit.message {
        out.push(format!("It sends: {}", line(message)));
    }
    out
}

/// Keep the title and the age of the report visible while scrolling.
pub(super) fn usage_page(height: usize) -> usize {
    height.saturating_sub(2).max(1)
}

/// Usage by provider, account and model (contract 13): nothing added across
/// them, the context window never added up, and spend apart from tokens.
pub(super) fn usage_lines(usage: &ThreadUsage) -> Vec<String> {
    fn n(v: Option<u64>) -> String {
        v.map_or("unknown".into(), |v| v.to_string())
    }
    let name = |v: &Option<String>| v.clone().unwrap_or_else(|| "unknown".into());
    let mut out = vec![];
    if usage.totals.is_empty() {
        out.push(String::new());
        out.push("No turn has reported anything yet.".into());
    }
    for total in &usage.totals {
        let u = &total.usage;
        out.push(String::new());
        out.push(format!(
            "{} | account {} | model {} | {} {}",
            name(&total.vendor),
            name(&u.account),
            name(&u.model),
            total.turns,
            if total.turns == 1 { "turn" } else { "turns" }
        ));
        out.push(format!(
            "  tokens  in {}  out {}  total {}",
            n(u.input_tokens),
            n(u.output_tokens),
            n(u.total_tokens)
        ));
        out.push(format!(
            "          cache read {}  cache write {}  thought {}",
            n(u.cached_read_tokens),
            n(u.cached_write_tokens),
            n(u.thought_tokens)
        ));
        let spend = match (&u.session_cost, &u.currency) {
            (Some(cost), Some(currency)) => format!("{cost} {currency}, the sessions so far"),
            _ => "unknown".into(),
        };
        out.push(format!("  spend   {spend}"));
        // The window of the last turn of this group; windows are never added.
        let last = usage.turns.iter().rev().find(|t| {
            t.vendor == total.vendor
                && t.usage.account == u.account
                && t.usage.model == u.model
                && t.usage.context_used.is_some()
        });
        let context = last.map_or("unknown".into(), |t| {
            format!(
                "{} of {} tokens, after its last report",
                n(t.usage.context_used),
                n(t.usage.context_size)
            )
        });
        out.push(format!("  context {context}"));
    }
    if usage.omitted > 0 {
        out.push(format!(
            "{} older turns count in the totals.",
            usage.omitted
        ));
    }
    out.push(String::new());
    out.push("Quota windows and resets: Poimen does not read them yet.".into());
    out
}

fn transfer_view(frame: &mut Frame<'_>, body: Rect, review: &super::Transfer, focused: bool) {
    let width = usize::from(body.width);
    let title = format!(
        "From {}. Write the context to carry over. Ctrl-S creates the linked thread; Enter there sends.",
        review.source.thread
    );
    let title_rows = rows(&title, width);
    let n = title_rows.len().min(usize::from(body.height) / 2);
    let lines = title_rows
        .into_iter()
        .take(n)
        .map(|r| Line::from(&title[r]))
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(lines), body);
    let editor = Rect::new(
        body.x,
        body.y + n as u16,
        body.width,
        body.height - n as u16,
    );
    let draft = &review.summary;
    let (row, column) = draft.place(width);
    let top = (row + 1).saturating_sub(usize::from(editor.height));
    let lines = rows(&draft.text, width)
        .into_iter()
        .skip(top)
        .take(usize::from(editor.height))
        .map(|r| Line::from(&draft.text[r]))
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(lines), editor);
    if focused {
        frame.set_cursor_position((
            editor.x + column.min(width - 1) as u16,
            editor.y + (row - top) as u16,
        ));
    }
}
