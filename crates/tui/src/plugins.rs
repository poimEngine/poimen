//! `:plugins`: review, approve and stop local plugins, and show their notices (#178). The daemon
//! decides, exactly as for `poimen plugin`. Plain ASCII, keyboard only, readable at 80 columns.
use crossterm::event::KeyCode;
use poimen_protocol::{PluginInfo, RequestBody, ResponseBody};

type Call<'a> = &'a mut dyn FnMut(RequestBody) -> Result<ResponseBody, String>;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct View {
    pub rows: Vec<PluginInfo>,
    /// Why there is nothing to show, or what the last action answered.
    pub note: Option<String>,
    /// The plugin and the fingerprint that the user is being asked to approve.
    pub confirm: Option<(String, String)>,
}

impl View {
    pub(crate) fn refresh(&mut self, call: Call<'_>) {
        self.take(call(RequestBody::PluginList));
        if self.rows.is_empty() && self.note.is_none() {
            self.note = Some("no plugins in ~/.config/poimen/plugins".into());
        }
    }

    /// True when the daemon accepted it.
    fn take(&mut self, answer: Result<ResponseBody, String>) -> bool {
        match answer {
            Ok(ResponseBody::Plugins { rows }) => {
                self.rows = rows;
                return true;
            }
            Ok(ResponseBody::Error { message, .. }) => self.note = Some(message),
            Ok(_) => self.note = Some("the daemon does not know about plugins".into()),
            Err(e) => self.note = Some(e),
        }
        false
    }

    /// The question on screen, only while the selected files are still the ones it was about.
    fn asked(&self, selected: usize) -> Option<&PluginInfo> {
        let (id, fingerprint) = self.confirm.as_ref()?;
        self.rows
            .get(selected)
            .filter(|r| &r.id == id && r.fingerprint.as_ref() == Some(fingerprint))
    }

    pub(crate) fn key(&mut self, key: KeyCode, selected: usize, call: Call<'_>) {
        let Some(row) = self.rows.get(selected).cloned() else {
            return;
        };
        let asked = self.asked(selected).is_some();
        let plugin = row.id.clone();
        let (request, done) = match key {
            KeyCode::Char('e') | KeyCode::Enter => {
                self.note = None;
                self.confirm = row.fingerprint.map(|f| (row.id, f));
                return;
            }
            // The daemon compares the fingerprint with the files again before it approves.
            KeyCode::Char('y') if asked => match self.confirm.take() {
                Some((plugin, fingerprint)) => (
                    RequestBody::PluginEnable {
                        plugin,
                        fingerprint,
                    },
                    "approved",
                ),
                None => return,
            },
            KeyCode::Char('d') => (
                RequestBody::PluginDisable { plugin },
                "stopped, not approved",
            ),
            KeyCode::Char('r') => (RequestBody::PluginReload { plugin }, "reloaded"),
            KeyCode::Char('n') => {
                self.confirm = None;
                return;
            }
            _ => return,
        };
        self.confirm = None;
        self.note = None;
        if self.take(call(request)) {
            self.note = Some(format!(
                "{}: {done}",
                self.rows.get(selected).map_or("", |r| &r.id)
            ));
        }
    }

    /// The modal's text and which line is the selected row, for a body of this size.
    pub fn lines(&self, selected: usize, width: usize, height: usize) -> (Vec<String>, usize) {
        let mut below = vec![String::new()];
        if let Some(r) = self.rows.get(selected) {
            if let Some(f) = &r.fingerprint {
                below.push(format!(" sha256 {f}"));
            }
            if let Some(e) = &r.error {
                below.push(format!(" error: {e}"));
            }
            if r.state() == "running-old" {
                below.push(" the files changed; the approved version is still running".into());
            }
        }
        if let Some(r) = self.asked(selected) {
            below.push(format!(" {} may:", r.id));
            for p in &r.permissions {
                let what = poimen_config::plugins::explain(p);
                below.push(format!("   {p}: {what}"));
            }
            below.push(" Approve this version and start it? y yes | n no".into());
        } else if let Some(note) = &self.note {
            below.push(format!(" {note}"));
        }
        // The rows give way first, so the question and its keys are never cut off.
        let room = height.saturating_sub(below.len() + 1).max(1);
        let start = selected
            .saturating_sub(room / 2)
            .min(self.rows.len().saturating_sub(room));
        let mut out = vec![format!(
            " {:<20} {:<14} {:<10} PERMISSIONS",
            "PLUGIN", "STATE", "VERSION"
        )];
        for (i, r) in self.rows.iter().enumerate().skip(start).take(room) {
            out.push(format!(
                "{}{:<20} {:<14} {:<10} {}",
                if i == selected { ">" } else { " " },
                cut(&r.id, 20),
                r.state(),
                cut(r.version.as_deref().unwrap_or("-"), 10),
                r.permissions.join(",")
            ));
        }
        out.extend(below);
        (
            out.iter().map(|l| cut(l, width)).collect(),
            1 + selected - start.min(selected),
        )
    }
}

fn cut(text: &str, max: usize) -> String {
    match text.chars().count() > max {
        true => text
            .chars()
            .take(max.saturating_sub(1))
            .chain(['~'])
            .collect(),
        false => text.to_owned(),
    }
}

/// Which notices this TUI has already shown.
#[derive(Debug, Default)]
pub(crate) struct Notices {
    seen: Option<u64>,
    unsupported: bool,
}

impl Notices {
    /// The newest notice since the last call, as one line. The first call only takes the position:
    /// what happened before this TUI opened is not news.
    pub(crate) fn poll(&mut self, call: Call<'_>) -> Option<String> {
        if self.unsupported {
            return None;
        }
        let after = self.seen.unwrap_or(u64::MAX);
        let (notices, last) = match call(RequestBody::PluginNotices { after }) {
            Ok(ResponseBody::PluginNotices { notices, last }) => (notices, last),
            Ok(_) => {
                self.unsupported = true;
                return None;
            }
            Err(_) => return None,
        };
        // The daemon started again and counts from zero: everything it has is new.
        if self.seen.is_some_and(|seen| last < seen) {
            self.seen = Some(0);
            return if last > 0 { self.poll(call) } else { None };
        }
        self.seen = Some(match notices.last() {
            Some(n) => n.seq,
            None => last,
        });
        let newest = notices.last()?;
        let more = match notices.len() - 1 {
            0 => String::new(),
            n => format!(" (+{n} more)"),
        };
        Some(format!(
            "[{} {}] {}{more}",
            newest.plugin, newest.session, newest.text
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use poimen_protocol::PluginNotice;

    fn row(id: &str, print: &str) -> PluginInfo {
        PluginInfo {
            id: id.into(),
            version: Some("1.0.0".into()),
            fingerprint: Some(print.into()),
            permissions: vec!["sessions.read".into(), "ui.notify".into()],
            enabled: false,
            approved: false,
            running: None,
            error: None,
        }
    }

    #[test]
    fn approving_needs_a_yes_to_the_files_on_screen() {
        let mut view = View {
            rows: vec![row("aviso", &"a".repeat(64)), row("otro", &"b".repeat(64))],
            ..View::default()
        };
        let mut sent = Vec::new();
        let mut call = |r: RequestBody| {
            sent.push(r);
            Ok(ResponseBody::Plugins { rows: Vec::new() })
        };
        view.key(KeyCode::Char('y'), 0, &mut call); // nothing was asked
        view.key(KeyCode::Char('e'), 0, &mut call);
        view.key(KeyCode::Char('y'), 1, &mut call); // another row is selected
        view.rows[0].fingerprint = Some("c".repeat(64));
        view.key(KeyCode::Char('y'), 0, &mut call); // the files changed after the question
        view.key(KeyCode::Char('e'), 0, &mut call);
        view.key(KeyCode::Char('n'), 0, &mut call);
        view.key(KeyCode::Char('y'), 0, &mut call);
        view.key(KeyCode::Char('e'), 0, &mut call);
        view.key(KeyCode::Char('y'), 0, &mut call);
        assert_eq!(
            sent,
            [RequestBody::PluginEnable {
                plugin: "aviso".into(),
                fingerprint: "c".repeat(64),
            }]
        );
    }

    #[test]
    fn the_question_fits_a_small_terminal_even_with_many_plugins() {
        let mut view = View {
            rows: (0..40)
                .map(|i| row(&format!("p{i}"), &"a".repeat(64)))
                .collect(),
            ..View::default()
        };
        view.rows[39].error = Some("x".repeat(300));
        view.confirm = Some(("p39".into(), "a".repeat(64)));
        let (lines, at) = view.lines(39, 74, 18);
        assert!(lines.len() <= 18 && lines.iter().all(|l| l.is_ascii() && l.len() <= 74));
        assert!(lines[at].starts_with(">p39"), "{lines:#?}");
        assert!(lines.iter().any(|l| l.contains(&"a".repeat(64))));
        assert!(lines.last().unwrap().contains("y yes | n no"));
        // An empty list still says what to do.
        let (lines, _) = View::default().lines(0, 74, 18);
        assert!(lines[0].contains("PLUGIN"));
    }

    #[test]
    fn notices_are_shown_once_and_survive_a_daemon_restart() {
        let mut have: Vec<u64> = vec![1, 2];
        let mut notices = Notices::default();
        let mut poll = |have: &[u64]| {
            notices.poll(&mut |r| {
                let RequestBody::PluginNotices { after } = r else {
                    panic!("{r:?}")
                };
                Ok(ResponseBody::PluginNotices {
                    notices: have
                        .iter()
                        .filter(|n| **n > after)
                        .map(|n| PluginNotice {
                            seq: *n,
                            plugin: "aviso".into(),
                            session: "s1".parse().unwrap(),
                            text: format!("n{n}"),
                        })
                        .collect(),
                    last: have.last().copied().unwrap_or(0),
                })
            })
        };
        assert_eq!(poll(&have), None);
        have.push(3);
        assert_eq!(poll(&have).as_deref(), Some("[aviso s1] n3"));
        assert_eq!(poll(&have), None);
        have.extend([4, 5]);
        assert_eq!(poll(&have).as_deref(), Some("[aviso s1] n5 (+1 more)"));
        // The daemon started again, with a notice already or not.
        assert_eq!(poll(&[1]).as_deref(), Some("[aviso s1] n1"));
        assert_eq!(poll(&[]), None);
        assert_eq!(poll(&[1]).as_deref(), Some("[aviso s1] n1"));
    }
}
