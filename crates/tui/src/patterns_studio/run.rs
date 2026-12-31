use super::*;
use poimen_domain::topology::WorkspaceId;
use poimen_protocol::v2::Uuid;
use poimen_sdk::{
    ControlClient,
    library::{FlowLaunch, Scope},
};
use std::time::{Duration, Instant};

pub(super) struct LaunchReview {
    plan: FlowLaunch,
    digest: String,
    lines: Vec<String>,
    scroll: u16,
}

impl PatternsStudio {
    pub(crate) fn select_for_run(&mut self, name: &str, goal: Option<&str>) -> Result<(), String> {
        self.filter.clear();
        let name = name.trim_start_matches('@');
        self.reload_patterns(Some(name))?;
        if self.current_pattern().is_none_or(|p| p.name != name) {
            return Err("Pattern is not available in this workspace".into());
        }
        self.open_run_form();
        if let (Some(form), Some(goal)) = (&mut self.form, goal) {
            form.fields[1].value = goal.to_owned();
        }
        Ok(())
    }

    /// Resolve the run-form effect into a daemon-reviewed launch for the host UI.
    pub fn prepare_launch(
        &mut self,
        socket: &Path,
        workspace: WorkspaceId,
        name: &str,
        flow: &Flow,
        goal: String,
        task_uid: Option<String>,
    ) -> Result<(), String> {
        if self.dirty {
            return Err("Save the draft before launching it".into());
        }
        let p = self.current_pattern().ok_or("Select a saved pattern")?;
        if p.name != name || &p.flow != flow {
            return Err("The selected diagram changed. Review it again.".into());
        }
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut client =
            ControlClient::connect_until(socket, deadline).map_err(|e| e.to_string())?;
        let cwd = self
            .cwd
            .canonicalize()
            .map_err(|e| e.to_string())?
            .into_os_string()
            .into_string()
            .map_err(|_| "Invalid workspace path")?;
        let scope = match p.tier {
            PatternTier::Project => Scope::Project { root: cwd.clone() },
            PatternTier::User => Scope::User,
            PatternTier::Builtin => Scope::Bundled,
        };
        let ws = workspace.to_string();
        let head = client
            .flow_head_until(&ws, &scope, name, deadline)
            .map_err(|e| e.to_string())?;
        if let Some(lib) = &self.library
            && p.tier != PatternTier::Builtin
        {
            let selected = lib.head(p.tier, name)?;
            if (selected.id, selected.revision) != (head.id, head.revision) {
                return Err(
                    "The saved revision changed. Reload the diagram before launching.".into(),
                );
            }
        }
        let (_, source) = client
            .open_flow_until(&ws, &scope, head.id, Some(head.revision), deadline)
            .map_err(|e| e.to_string())?;
        let published = match head.format {
            poimen_sdk::library::Format::Toml => patterns::parse_toml(&source)?,
            poimen_sdk::library::Format::Json => patterns::parse_json(source.as_bytes())?,
        };
        if published != *flow {
            return Err("The saved flow changed. Reload the diagram before launching.".into());
        }
        let brief = serde_json::to_string(&(&task_uid, &goal)).map_err(|e| e.to_string())?;
        let plan = FlowLaunch {
            options: Default::default(),
            workspace: ws,
            scope,
            id: head.id,
            revision: head.revision,
            request_id: self.run_request.unwrap_or_else(Uuid::now_v7),
            cwd,
            input_revision: poimen_daemon::controllers::patterns::result_hash(&brief),
            goal,
            task_uid,
        };
        let review = plan
            .review(&mut client, deadline)
            .map_err(|e| e.to_string())?;
        let mut lines = vec![
            format!("{name} · {}", plan.workspace),
            format!("Project: {}", plan.cwd),
            format!("Revision: {}", plan.revision),
            format!(
                "Task: {}",
                plan.task_uid.as_deref().unwrap_or("custom goal")
            ),
            format!("Goal: {}", plan.goal),
        ];
        let digest = review["review"]
            .as_str()
            .ok_or("Missing review digest")?
            .to_owned();
        if let Some(details) = review["nodes"].as_array() {
            lines.extend(details.iter().filter_map(|v| v.as_str().map(str::to_owned)));
        } else {
            lines.extend(Self::binding_lines(&review)?);
        }
        self.notice.clear();
        self.launch_review = Some(LaunchReview {
            plan,
            digest,
            lines,
            scroll: 0,
        });
        self.form = None;
        Ok(())
    }

    pub(crate) fn start_reviewed(&self, socket: &Path) -> Result<Uuid, String> {
        let review = self
            .launch_review
            .as_ref()
            .ok_or("Review a saved flow first")?;
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut client =
            ControlClient::connect_until(socket, deadline).map_err(|e| e.to_string())?;
        review
            .plan
            .start(&mut client, Some(review.digest.clone()), deadline)
            .map(|r| r.0)
            .map_err(|e| e.to_string())
    }

    pub(super) fn review_key(&mut self, key: KeyEvent) -> Option<StudioEffect> {
        let review = self.launch_review.as_mut()?;
        match key.code {
            KeyCode::Esc | KeyCode::Char('n') => {
                self.launch_review = None;
                self.notice = "Launch cancelled".into();
            }
            KeyCode::Down | KeyCode::Char('j') => {
                review.scroll = review
                    .scroll
                    .saturating_add(1)
                    .min((review.lines.len() - 1) as u16)
            }
            KeyCode::Up | KeyCode::Char('k') => review.scroll = review.scroll.saturating_sub(1),
            KeyCode::Enter | KeyCode::Char('y') => return Some(StudioEffect::ConfirmLaunch),
            _ => {}
        }
        Some(StudioEffect::Stay)
    }
    pub(super) fn render_review(&self, frame: &mut Frame<'_>, area: Rect) -> bool {
        let Some(r) = &self.launch_review else {
            return false;
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .title(" Review flow launch · Enter start · Esc cancel · ↑↓ scroll ");
        let rect = block.inner(area);
        frame.render_widget(block, area);
        let mut lines: Vec<Line> = r.lines.iter().map(|s| Line::from(s.as_str())).collect();
        if !self.notice.is_empty() {
            lines.insert(0, Line::from(self.notice.as_str()));
        }
        frame.render_widget(
            Paragraph::new(lines)
                .wrap(ratatui::widgets::Wrap { trim: false })
                .scroll((r.scroll, 0)),
            rect,
        );
        true
    }
}
