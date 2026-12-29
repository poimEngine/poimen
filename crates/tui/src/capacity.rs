//! Live queue inspector. Reconnect on every poll so a daemon restart preserves selection.
use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind},
    execute,
    terminal::{self, EnterAlternateScreen, LeaveAlternateScreen},
};
use poimen_sdk::{PoimenClient, WorkspaceId, capacity::*};
use ratatui::{
    Terminal,
    backend::CrosstermBackend,
    widgets::{Paragraph, Wrap},
};
use std::{
    io,
    path::Path,
    time::{Duration, Instant},
};

pub fn lines(task: &CapacityTask, preview: bool) -> Vec<String> {
    let d = &task.decision;
    let mut out = vec![
        format!("{}  {}  {:?}", task.workspace, task.name, task.state),
        if preview {
            "Preview only".into()
        } else {
            format!("Request  {}", task.request_id)
        },
        format!(
            "Demand   {} MiB    Priority {}    Pressure {}",
            d.demand_bytes >> 20,
            task.priority,
            match d.pressure {
                Some(true) => "high",
                Some(false) => "normal",
                None => "unknown or manual",
            }
        ),
        format!("Selected {}", d.selected.as_deref().unwrap_or("none")),
        task.reason.clone(),
    ];
    if !preview {
        for chunk in task.transitions.chunks(3) {
            out.push(
                chunk
                    .iter()
                    .map(|s| format!("{s:?}"))
                    .collect::<Vec<_>>()
                    .join(" -> "),
            );
        }
    }
    if let Some(id) = &task.session {
        out.push(format!("Session  {id}"))
    }
    for row in &d.candidates {
        let report = row.report.as_ref();
        let age = report
            .and_then(|r| r.age_ms)
            .map_or("?".into(), |n| format!("{n}ms"));
        let margin = row
            .margin_bytes
            .map_or("?".into(), |n| format!("{:+.1}", n as f64 / 1048576.0));
        let slots = report
            .filter(|_| row.machine != "local")
            .map_or("-".into(), |r| r.slots.to_string());
        out.push(format!("  {}", row.machine));
        out.push(format!("  Margin {margin} MiB   Age {age}   Slots {slots}"));
        out.push(format!(
            "  {}",
            row.exclusion.as_deref().unwrap_or("eligible")
        ));
    }
    out.push(
        match task.state {
            TaskState::Waiting => {
                "Free memory or a slot, check connectivity, or wait for a fresh sample."
            }
            TaskState::ApprovalRequired | TaskState::Denied => {
                "Check the user autonomy policy and the destination's mesh quota."
            }
            TaskState::Reconciling | TaskState::CancelPending => {
                "Reconnect the assigned host. Keep the same request ID."
            }
            TaskState::Finished => "Result acknowledged.",
            TaskState::Cancelled => "No pending work.",
            _ => "The assigned host owns this attempt.",
        }
        .into(),
    );
    out
}

struct Restore;
impl Drop for Restore {
    fn drop(&mut self) {
        let _ = execute!(io::stdout(), LeaveAlternateScreen, crossterm::cursor::Show);
        let _ = terminal::disable_raw_mode();
    }
}

pub fn watch(
    socket: &Path,
    workspace: WorkspaceId,
    mut task: CapacityTask,
    preview: bool,
) -> Result<(), String> {
    let msg = |e: io::Error| e.to_string();
    terminal::enable_raw_mode().map_err(msg)?;
    let _restore = Restore;
    execute!(io::stdout(), EnterAlternateScreen).map_err(msg)?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout())).map_err(msg)?;
    let mut scroll = 0u16;
    let mut offline = false;
    let mut next = Instant::now();
    let mut confirm = false;
    loop {
        let body = lines(&task, preview).join("\n");
        terminal
            .draw(|frame| {
                let mut area = frame.area();
                let footer = if offline {
                    "Disconnected. Retrying show   q quit"
                } else if confirm {
                    "Cancel this request?   y confirm   Esc back"
                } else if preview {
                    "Up/down scroll   q quit"
                } else {
                    "Up/down scroll   c cancel   q quit"
                };
                area.height = area.height.saturating_sub(1);
                frame.render_widget(
                    Paragraph::new(body)
                        .wrap(Wrap { trim: false })
                        .scroll((scroll, 0)),
                    area,
                );
                area.y += area.height;
                area.height = 1;
                frame.render_widget(Paragraph::new(footer), area);
            })
            .map_err(msg)?;
        let mut cancel = false;
        if event::poll(Duration::from_millis(200)).map_err(msg)?
            && let Event::Key(k) = event::read().map_err(msg)?
            && k.kind == KeyEventKind::Press
        {
            match k.code {
                KeyCode::Char('q') => return Ok(()),
                KeyCode::Esc => confirm = false,
                KeyCode::Up => scroll = scroll.saturating_sub(1),
                KeyCode::Down => {
                    scroll = scroll
                        .saturating_add(1)
                        .min(lines(&task, preview).len() as u16)
                }
                KeyCode::Char('c') if !preview && !offline => confirm = true,
                KeyCode::Char('y') if confirm => {
                    cancel = true;
                    confirm = false
                }
                _ => {}
            }
        }
        if !preview && (cancel || Instant::now() >= next) {
            let request_id = task.request_id;
            let action = if cancel {
                TaskAction::Cancel { request_id }
            } else {
                TaskAction::Show { request_id }
            };
            match PoimenClient::connect(socket).and_then(|mut c| c.capacity_task(workspace, action))
            {
                Ok(updated) => {
                    task = updated;
                    offline = false
                }
                Err(_) => {
                    offline = true;
                    confirm = false
                }
            }
            next = Instant::now() + Duration::from_millis(500);
        }
    }
}
