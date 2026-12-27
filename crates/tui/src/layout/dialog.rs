//! Workspace dialogs own the mouse while leaving the PTY geometry intact.
use super::*;

pub(super) fn render(
    frame: &mut Frame<'_>,
    state: &ViewState,
    metrics: &mut LayoutMetrics,
    title: &str,
    lines: Vec<Line<'_>>,
    buttons: &[(&str, HitAction)],
) -> Rect {
    let area = frame.area();
    frame
        .buffer_mut()
        .set_style(area, Style::default().add_modifier(Modifier::DIM));
    metrics.regions.clear();
    metrics.sidebar_rect = None;
    metrics.agents_rect = None;
    let w = area.width.min(56);
    let h = area.height.min(7);
    let rect = Rect::new(
        area.x + (area.width - w) / 2,
        area.y + (area.height - h) / 2,
        w,
        h,
    );
    let mut style = Style::default().add_modifier(Modifier::BOLD);
    if !state.effective_ascii() {
        style = style.fg(resolve_palette(&state.theme).accent_prefix);
    }
    let block = Block::default()
        .borders(Borders::ALL)
        .border_set(active_border_set(state))
        .border_style(style)
        .title(title);
    let inner = block.inner(rect);
    frame.render_widget(Clear, rect);
    frame.render_widget(Paragraph::new(lines).block(block), rect);
    if inner.height >= 4 {
        let mut x = inner.x + 1;
        for (i, &(text, action)) in buttons.iter().enumerate() {
            let width = text.len() as u16;
            if x + width > inner.right() {
                break;
            }
            let rect = Rect::new(x, inner.bottom() - 1, width, 1);
            let button = if i == 0 {
                Style::default().add_modifier(Modifier::REVERSED)
            } else {
                style
            };
            frame.render_widget(Paragraph::new(text).style(button), rect);
            metrics.regions.push(HitRegion { rect, action });
            x += width + 2;
        }
    }
    inner
}

pub fn unavailable(frame: &mut Frame<'_>, state: &ViewState, metrics: &mut LayoutMetrics) {
    render(
        frame,
        state,
        metrics,
        " Close unavailable ",
        vec![
            Line::from(" The running daemon cannot close tabs or workspaces."),
            Line::from(" Restart it with the updated Poimen and reopen TUI."),
            Line::from(" No sessions were stopped."),
        ],
        &[("[Esc Back]", HitAction::CancelClose)],
    );
}

pub fn rename(
    frame: &mut Frame<'_>,
    state: &ViewState,
    metrics: &mut LayoutMetrics,
    target: &str,
    name: &str,
    error: Option<&str>,
) {
    let kind = if target.contains(":t") {
        "tab"
    } else if target.contains(":p") {
        "pane"
    } else {
        "workspace"
    };
    let title = format!(" Rename {kind} {target} ");
    let hint = error.unwrap_or("Up to 32 characters. Leave blank to reset.");
    let inner = render(
        frame,
        state,
        metrics,
        &title,
        vec![
            Line::from(" Name"),
            Line::default(),
            Line::from(format!(" {hint}")),
        ],
        &[
            ("[Enter Save]", HitAction::SaveRename),
            ("[Esc Cancel]", HitAction::CancelRename),
            ("[Ctrl-u Clear]", HitAction::ClearRename),
        ],
    );
    if inner.height >= 2 && inner.width > 2 {
        let field = Rect::new(inner.x + 1, inner.y + 1, inner.width - 2, 1);
        let width = Span::raw(name).width();
        let scroll = width.saturating_sub(usize::from(field.width - 1));
        frame.render_widget(
            Paragraph::new(name)
                .scroll((0, scroll as u16))
                .style(Style::default().add_modifier(Modifier::REVERSED)),
            field,
        );
        frame.set_cursor_position(Position::new(field.x + (width - scroll) as u16, field.y));
    }
}
