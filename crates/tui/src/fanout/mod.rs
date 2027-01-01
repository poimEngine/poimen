//! The comparison of a fan-out's attempts. See `docs/architecture/fanout.md`.

use crate::chat::text::{fit, line, width as columns};
use poimen_protocol::v2::fanout::{
    AttemptInfo, AttemptState, ChecksState, FanoutInfo, FanoutState, short_id,
};
use std::time::{SystemTime, UNIX_EPOCH};

mod calls;
mod studio;
pub use calls::{FanoutUpdate, explain, publish, spawn};
pub use studio::{FanoutEffect, FanoutStartForm, FanoutStudio};

const ASCII_BORDER: ratatui::symbols::border::Set<'static> = ratatui::symbols::border::Set {
    top_left: "+",
    top_right: "+",
    bottom_left: "+",
    bottom_right: "+",
    vertical_left: "|",
    vertical_right: "|",
    horizontal_top: "-",
    horizontal_bottom: "-",
};

/// From this width on, each row also has the account, the reason and how
/// long the check took.
const WIDE: u16 = 140;

/// The header, the column names and one row per attempt, none wider than
/// `width`. With `ascii`, every other character becomes `?`.
pub fn lines(info: &FanoutInfo, width: u16, ascii: bool) -> Vec<String> {
    let wide = width >= WIDE;
    let most = usize::from(width);
    let plain = |text: &str| {
        let text = line(text);
        match ascii {
            true => text.replace(|c: char| !c.is_ascii(), "?"),
            false => text,
        }
    };
    let state = match info.state {
        FanoutState::Running => "running",
        FanoutState::Done => "done",
        FanoutState::Picked => "picked",
        FanoutState::Cancelled => "cancelled",
        FanoutState::Discarded => "discarded",
    };
    let base = format!(
        "  base {}@{}   {state}",
        fit(&plain(&info.base_branch), 24),
        info.base_rev.get(..6).unwrap_or(&info.base_rev),
    );
    let name = format!("Fan-out {} \"", short_id(info.fanout));
    let room = most.saturating_sub(name.len() + columns(&base) + 1);
    let task = fit(&plain(info.task.lines().next().unwrap_or_default()), room);
    let mut titles =
        " #  provider          state     files  +/-      checks  time   cost".to_owned();
    if wide {
        titles += "     account       check time  reason";
    }
    let mut out = vec![format!("{name}{task}\"{base}"), titles];
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);
    for a in &info.attempts {
        let mut row = row(a, now, &plain);
        if wide {
            let account = a.spec.account.as_deref().unwrap_or("-");
            let took = a.checks_ms.map_or("-".into(), |ms| duration(ms as i64));
            let reason = match a.reason.is_empty() {
                true => "-",
                false => &a.reason,
            };
            row = format!(
                "{row:<71} {:<13} {took:<11} {}",
                fit(&plain(account), 13),
                plain(reason)
            );
        }
        out.push(row);
    }
    out.into_iter().map(|l| fit(&l, most)).collect()
}

fn row(a: &AttemptInfo, now: i64, plain: &impl Fn(&str) -> String) -> String {
    let mut provider = a.spec.vendor.clone();
    if let Some(account) = &a.spec.account {
        provider = format!("{provider}:{account}");
    }
    if let Some(role) = &a.spec.role {
        provider = format!("{provider}@{role}");
    }
    let provider = fit(&plain(&provider), 17);
    let pad = " ".repeat(18usize.saturating_sub(columns(&provider)));
    let state = match a.state {
        AttemptState::Starting => "starting",
        AttemptState::Running => "running",
        AttemptState::Finished => "finished",
        AttemptState::Failed => "failed",
        AttemptState::Stopped => "stopped",
        AttemptState::Discarded => "discarded",
    };
    let files = a.files.map_or("-".into(), |n| count(n.into()));
    let delta = match (a.added, a.removed) {
        (Some(added), Some(removed)) => format!("+{}/-{}", count(added), count(removed)),
        _ => "-".into(),
    };
    let checks = match a.checks {
        ChecksState::None => "-",
        ChecksState::Running => "running",
        ChecksState::Passed => "pass",
        ChecksState::Failed => "fail",
        ChecksState::Error => "error",
    };
    let time = a.started_ms.map_or("-".into(), |from| {
        duration(a.finished_ms.unwrap_or(now) - from)
    });
    let cost = a.cost_micros.map_or("-".into(), |micros| {
        let cents = micros.saturating_add(5_000) / 10_000;
        format!("${}.{:02}", cents / 100, cents % 100)
    });
    format!(
        " {}  {provider}{pad}{state:<9} {files:>5}  {delta:<8} {checks:<7} {time:<6} {cost}",
        a.index
    )
}

/// At most five characters.
fn count(n: u64) -> String {
    match n {
        0..10_000 => n.to_string(),
        10_000..1_000_000 => format!("{}k", n / 1_000),
        _ => format!("{}M", n / 1_000_000),
    }
}

fn duration(ms: i64) -> String {
    let s = ms.max(0) / 1_000;
    match s / 3_600 {
        0 => format!("{}m{:02}s", s / 60, s % 60),
        h => format!("{h}h{:02}m", s / 60 % 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use poimen_protocol::v2::Uuid;
    use poimen_protocol::v2::fanout::*;

    fn attempt(index: u8, vendor: &str, account: Option<&str>, role: Option<&str>) -> AttemptInfo {
        AttemptInfo {
            index,
            spec: AttemptSpec {
                vendor: vendor.into(),
                account: account.map(Into::into),
                role: role.map(Into::into),
                mode: None,
            },
            thread: None,
            worktree: None,
            branch: None,
            state: AttemptState::Finished,
            reason: String::new(),
            checks: ChecksState::Passed,
            checks_exit: Some(0),
            checks_ms: Some(42_000),
            started_ms: Some(1_000),
            finished_ms: Some(131_000),
            files: Some(3),
            added: Some(42),
            removed: Some(7),
            tokens: Some(10),
            cost_micros: Some(310_000),
        }
    }

    fn info() -> FanoutInfo {
        let mut failed = attempt(2, "codex", Some("trabajo"), None);
        failed.checks = ChecksState::Failed;
        failed.reason = "adapter_exit".into();
        FanoutInfo {
            fanout: Uuid::from_u128(0x01a2),
            workspace: "w1".into(),
            base_rev: "3f2c1a".repeat(7)[..40].into(),
            base_branch: "main".into(),
            task: "add retry to fetch".into(),
            checks: vec![],
            state: FanoutState::Done,
            winner: None,
            pull_request: None,
            created_ms: 1,
            attempts: vec![
                attempt(1, "claude", None, None),
                failed,
                attempt(3, "claude", None, Some("reviewer")),
            ],
        }
    }

    #[test]
    fn table_fits_80_columns() {
        let out = lines(&info(), 80, true);
        assert_eq!(
            out[..3],
            [
                "Fan-out 000001a2 \"add retry to fetch\"  base main@3f2c1a   done",
                " #  provider          state     files  +/-      checks  time   cost",
                " 1  claude            finished      3  +42/-7   pass    2m10s  $0.31",
            ]
        );
        assert!(out[3].starts_with(" 2  codex:trabajo     finished"));
        assert!(out[4].starts_with(" 3  claude@reviewer "));

        // Nothing long or foreign widens it or leaves ASCII.
        let mut odd = info();
        odd.task = "añade\u{1b}[2J reintentos ".repeat(20);
        odd.base_branch = "feature/".repeat(20);
        let a = &mut odd.attempts[0];
        a.spec.account = Some("cuenta-ñ".repeat(10));
        (a.files, a.added, a.removed) = (Some(123_456), Some(9_999_999), Some(9_999_999));
        a.state = AttemptState::Discarded;
        let out = lines(&odd, 80, true);
        assert!(
            out.iter().all(|l| l.is_ascii() && l.len() <= 80),
            "{out:#?}"
        );
        assert!(!out.concat().contains('\u{1b}'));
        assert!(out[0].ends_with("done"), "{}", out[0]);
    }

    #[test]
    fn wide_table_adds_columns() {
        let narrow = lines(&info(), 139, false);
        assert!(!narrow[1].contains("account"));
        let wide = lines(&info(), 140, false);
        for column in ["account", "check time", "reason"] {
            assert!(wide[1].contains(column), "{}", wide[1]);
        }
        for value in ["trabajo", "0m42s", "adapter_exit"] {
            assert!(wide[3].contains(value), "{}", wide[3]);
        }
    }

    #[test]
    fn cost_not_reported_is_a_dash() {
        let mut info = info();
        info.attempts[0].cost_micros = None;
        assert!(lines(&info, 80, true)[2].ends_with("2m10s  -"));
    }
}
