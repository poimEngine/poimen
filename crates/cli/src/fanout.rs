//! `poimen fanout`: one task, several agents. The daemon owns every rule.
use crate::{CliError, json_cli, pr, thread};
use poimen_protocol::FrameError;
use poimen_protocol::v2::Uuid;
use poimen_protocol::v2::fanout::{AttemptSpec, DiscardItem, FanoutInfo};
use poimen_protocol::v2::git::GitPath;
use poimen_protocol::v2::pulls::PullDraft;
use poimen_protocol::v2::threads::PermissionMode;
use poimen_protocol::v2::{MAX_DEADLINE_MS, Reply};
use poimen_sdk::{ControlClient, ControlError, SdkError, fanout};
use std::io::{ErrorKind, IsTerminal};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::{Duration, Instant};

const USAGE: &str = "\
usage: poimen fanout start W --attempt claude --attempt codex:trabajo --attempt claude@reviewer [--checks 'cargo test'] [--mode edit] -- TASK...
       poimen fanout list [W] | show ID | cancel ID
       poimen fanout pick ID N [--title T] [--description-file F] [--draft] [--confirm TOKEN]
       poimen fanout discard ID [N...] [--confirm TOKEN]
An attempt is VENDOR[:ACCOUNT][@ROLE]. Every command accepts --json";

/// `VENDOR[:ACCOUNT][@ROLE]`.
fn parse_attempt(s: &str) -> Result<AttemptSpec, String> {
    let (head, role) = match s.split_once('@') {
        Some((head, role)) => (head, Some(role)),
        None => (s, None),
    };
    let (vendor, account) = match head.split_once(':') {
        Some((vendor, account)) => (vendor, Some(account)),
        None => (head, None),
    };
    if vendor.is_empty() || account == Some("") || role == Some("") {
        return Err(format!(
            "`{s}` is not an attempt: use VENDOR[:ACCOUNT][@ROLE]"
        ));
    }
    Ok(AttemptSpec {
        vendor: vendor.into(),
        account: account.map(Into::into),
        role: role.map(Into::into),
        mode: None,
    })
}

#[derive(Default)]
struct Args {
    json: bool,
    draft: bool,
    attempts: Vec<String>,
    checks: Option<String>,
    mode: Option<String>,
    title: Option<String>,
    description_file: Option<String>,
    confirm: Option<String>,
    plain: Vec<String>,
    task: Option<String>,
}

fn arguments(args: &[String], allowed: &[&str]) -> Option<Args> {
    let mut found = Args::default();
    let end = args.iter().position(|a| a == "--");
    found.task = end.map(|at| args[at + 1..].join(" "));
    let mut args = args[..end.unwrap_or(args.len())].iter();
    while let Some(arg) = args.next().map(String::as_str) {
        if arg.starts_with('-') && arg != "--json" && !allowed.contains(&arg) {
            return None;
        }
        let slot = match arg {
            "--json" => {
                found.json = true;
                continue;
            }
            "--draft" => {
                found.draft = true;
                continue;
            }
            "--attempt" => {
                found.attempts.push(args.next()?.clone());
                continue;
            }
            "--checks" => &mut found.checks,
            "--mode" => &mut found.mode,
            "--title" => &mut found.title,
            "--description-file" => &mut found.description_file,
            "--confirm" => &mut found.confirm,
            plain => {
                found.plain.push(plain.into());
                continue;
            }
        };
        if slot.replace(args.next()?.clone()).is_some() {
            return None;
        }
    }
    Some(found)
}

/// How a failure is told: its code with `--json`, and a reason a person can act on.
fn failed(json: bool, code: &str, message: impl Into<String>) -> CliError {
    let message = message.into();
    match json {
        true => json_cli::runtime_err(code, message),
        false => CliError::Message(format!("{message} ({code})")),
    }
}

fn refused(json: bool, error: ControlError) -> CliError {
    let ControlError::Rejected { code, message } = error else {
        if matches!(error, ControlError::MissingCapability(_)) {
            let only = "only the operator can do this, from a terminal outside Poimen, \
                        with a daemon that supports fan-outs";
            return failed(json, "unsupported_capability", only);
        }
        return match json {
            true => json_cli::control_error(error),
            false => CliError::Message(error.to_string()),
        };
    };
    let message = match code.as_str() {
        "fanout_base_dirty" => {
            "commit or stash the changes of the repository first (untracked files count too)".into()
        }
        // Its generic words speak of workspaces and resources.
        "not_found" => "no such fan-out or attempt".into(),
        // The daemon's words for any stale version: the token or the state changed.
        "conflict" if message == code || message.starts_with("read the current version") => {
            "the fan-out does not allow this now (attempts still running, or another pick or \
             discard under way), or it changed since you looked: check `poimen fanout show`, \
             then review it again without --confirm"
                .into()
        }
        "publish_failed" => format!("not published: {message}"),
        _ => message,
    };
    failed(json, &code, message)
}

/// The daemon takes at most this long for one request.
fn deadline() -> Instant {
    Instant::now() + Duration::from_millis(MAX_DEADLINE_MS)
}

fn connect(runtime: &Path, json: bool) -> Result<ControlClient, CliError> {
    let soon = Instant::now() + Duration::from_secs(8);
    ControlClient::connect_until(&poimen_daemon::socket_path(runtime), soon)
        .map_err(|e| refused(json, e))
}

fn print_json(reply: &Reply) {
    println!("{}", thread::safe(&serde_json::json!(reply).to_string()));
}

/// The full id, which the other commands take, above the table.
fn table(info: &FanoutInfo) -> String {
    let mut out = format!("ID {}\n", info.fanout);
    for row in poimen_tui::fanout::lines(info, 80, false) {
        out += &format!("{row}\n");
    }
    if let Some(url) = &info.pull_request {
        out += &format!("Pull request {url}\n");
    }
    out
}

fn show(json: bool, info: FanoutInfo) {
    if !json {
        return print!("{}", table(&info));
    }
    print_json(&Reply::Fanout {
        fanout: Box::new(info),
    });
}

/// After a preview: ask on a terminal. Anywhere else, fail and give the token.
fn confirmed(json: bool, question: &str, token: &str) -> Result<bool, CliError> {
    if json || !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        if !json {
            println!("To go ahead, repeat the same command with:");
            println!("  --confirm {token}");
        }
        let nothing = "nothing was done: it needs --confirm TOKEN";
        return Err(failed(json, "confirmation_required", nothing));
    }
    let yes = pr::ask(question)?;
    if !yes {
        println!("Nothing was done.");
    }
    Ok(yes)
}

fn preview(mut draft: PullDraft) -> String {
    // Unlike `pr create`, a pick commits what is pending.
    let pending = std::mem::take(&mut draft.uncommitted);
    let mut out = pr::show(&draft);
    if pending {
        out += "The uncommitted changes of the attempt will be committed and included.\n";
    }
    out
}

fn discards(items: &[DiscardItem]) -> String {
    let mut out = "This removes these worktrees and branches. The threads stay in history, \
                   and a picked attempt keeps its branch.\n"
        .to_owned();
    for item in items {
        let flags = [
            (item.missing, "worktree already missing"),
            (item.dirty, "uncommitted changes"),
            (item.unmerged, "unmerged commits"),
        ];
        let flags: Vec<_> = flags
            .iter()
            .filter_map(|(on, t)| on.then_some(*t))
            .collect();
        out += &format!("  {}  {}  {}", item.index, item.worktree, item.branch);
        if !flags.is_empty() {
            out += &format!("  [{}]", flags.join(", "));
        }
        out += "\n";
    }
    out
}

/// How long a confirmed pick is repeated while it is being published.
const PICK_PATIENCE: Duration = Duration::from_secs(600);
const PICK_PAUSE: Duration = Duration::from_secs(2);

/// The request ran out of time, or the publication it started still runs.
/// Nothing else is worth repeating: a stale token or a refusal stays so.
fn unfinished(error: &ControlError) -> bool {
    match error {
        ControlError::DeadlineExpired => true,
        ControlError::Rejected { code, .. } => code == "already_running",
        ControlError::Transport(SdkError::Frame(FrameError::Io(e))) => {
            matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock)
        }
        _ => false,
    }
}

/// A push can outlast one request, and the daemon goes on with it. Repeating
/// the same confirmation finds the same pull request.
fn publish(
    runtime: &Path,
    mut client: ControlClient,
    (fan, attempt, token): (Uuid, u8, &str),
    wanted: fanout::Wanted,
    json: bool,
) -> Result<(FanoutInfo, String), CliError> {
    let end = Instant::now() + PICK_PATIENCE;
    let mut said = json;
    loop {
        let error = match fanout::pick(&mut client, fan, attempt, token, wanted, deadline()) {
            Ok(picked) => return Ok(picked),
            Err(error) => error,
        };
        if !unfinished(&error) && !matches!(error, ControlError::Transport(_)) {
            return Err(refused(json, error));
        }
        if !unfinished(&error) || Instant::now() + PICK_PAUSE >= end {
            let again = format!(
                "no answer yet, and publishing may go on. Repeat the same command with \
                 --confirm {token}: it finds the pull request if it was created"
            );
            return Err(failed(json, "deadline_expired", again));
        }
        if !said {
            eprintln!("Still publishing, waiting for it...");
            said = true;
        }
        std::thread::sleep(PICK_PAUSE);
        // A cut request leaves its connection unusable.
        client = connect(runtime, json)?;
    }
}

pub(crate) fn run(runtime: &Path, args: &[String]) -> Result<(), CliError> {
    let usage = || CliError::Usage {
        json: args.iter().any(|a| a == "--json"),
        message: USAGE.into(),
    };
    let (command, rest) = args.split_first().ok_or_else(usage)?;
    let allowed: &[&str] = match command.as_str() {
        "start" => &["--attempt", "--checks", "--mode"],
        "list" | "show" | "cancel" => &[],
        "pick" => &["--title", "--description-file", "--draft", "--confirm"],
        "discard" => &["--confirm"],
        _ => return Err(usage()),
    };
    let a = arguments(rest, allowed).ok_or_else(usage)?;
    if a.task.is_some() != (command == "start") {
        return Err(usage());
    }
    let json = a.json;
    let refused = |e| refused(json, e);
    let id = |text: &String| text.parse::<Uuid>().map_err(|_| usage());
    match (command.as_str(), &a.plain[..]) {
        ("start", [workspace]) => {
            let task = a.task.clone().unwrap_or_default();
            if task.trim().is_empty() || a.attempts.is_empty() {
                return Err(usage());
            }
            let mode: Option<PermissionMode> = match &a.mode {
                Some(mode) => {
                    Some(serde_json::from_value(mode.as_str().into()).map_err(|_| usage())?)
                }
                None => None,
            };
            let mut attempts = Vec::new();
            for text in &a.attempts {
                let spec = parse_attempt(text).map_err(|message| CliError::Usage {
                    json,
                    message: format!("{message}\n{USAGE}"),
                })?;
                attempts.push(AttemptSpec { mode, ..spec });
            }
            // One string, so that quotes and `&&` mean what they do in a shell.
            let checks = match a.checks.as_deref() {
                Some(text) if text.trim().is_empty() => return Err(usage()),
                Some(text) => vec!["sh".into(), "-c".into(), text.into()],
                None => Vec::new(),
            };
            let cwd = std::env::current_dir()
                .and_then(|d| d.canonicalize())
                .map_err(|e| {
                    failed(
                        json,
                        "io_error",
                        format!("cannot read the current directory: {e}"),
                    )
                })?;
            let info = fanout::start(
                &mut connect(runtime, json)?,
                workspace,
                Uuid::now_v7(),
                GitPath::new(cwd.as_os_str().as_bytes()),
                &task,
                attempts,
                checks,
                deadline(),
            )
            .map_err(refused)?;
            show(json, info);
        }
        ("list", workspace @ ([] | [_])) => {
            let workspace = workspace.first().map(String::as_str);
            let fanouts = fanout::list(&mut connect(runtime, json)?, workspace, deadline())
                .map_err(refused)?;
            if json {
                print_json(&Reply::Fanouts { fanouts });
            } else if fanouts.is_empty() {
                println!("No fan-outs.");
            } else {
                let tables: Vec<_> = fanouts.iter().map(table).collect();
                print!("{}", tables.join("\n"));
            }
        }
        ("show", [fan]) => {
            let info = fanout::get(&mut connect(runtime, json)?, id(fan)?, deadline());
            show(json, info.map_err(refused)?);
        }
        ("cancel", [fan]) => {
            let info = fanout::cancel(&mut connect(runtime, json)?, id(fan)?, deadline());
            show(json, info.map_err(refused)?);
        }
        ("pick", [fan, attempt]) => {
            let fan = id(fan)?;
            let attempt: u8 = attempt.parse().map_err(|_| usage())?;
            let description = match &a.description_file {
                Some(file) => Some(pr::description(Some(file))?),
                None => None,
            };
            let wanted = fanout::Wanted {
                title: a.title.as_deref(),
                description: description.as_deref(),
                draft: a.draft,
            };
            let mut client = connect(runtime, json)?;
            let token = match a.confirm.clone() {
                Some(token) => token,
                None => {
                    let (draft, token) =
                        fanout::pick_preview(&mut client, fan, attempt, wanted, deadline())
                            .map_err(refused)?;
                    if json {
                        print_json(&Reply::FanoutPickPreview {
                            draft: Box::new(draft),
                            confirm: token.clone(),
                        });
                    } else {
                        print!("{}", preview(draft));
                    }
                    if !confirmed(json, "Publish this attempt?", &token)? {
                        return Ok(());
                    }
                    token
                }
            };
            let (info, url) = publish(runtime, client, (fan, attempt, &token), wanted, json)?;
            if json {
                print_json(&Reply::FanoutPicked {
                    fanout: Box::new(info),
                    url,
                });
            } else {
                println!("{url}");
            }
        }
        ("discard", [fan, numbers @ ..]) => {
            let fan = id(fan)?;
            let numbers = numbers
                .iter()
                .map(|n| n.parse::<u8>().map_err(|_| usage()))
                .collect::<Result<Vec<_>, _>>()?;
            let mut client = connect(runtime, json)?;
            let token = match a.confirm.clone() {
                Some(token) => token,
                None => {
                    let (items, token) =
                        fanout::discard_preview(&mut client, fan, &numbers, deadline())
                            .map_err(refused)?;
                    if items.is_empty() && !json {
                        println!("Nothing to discard.");
                        return Ok(());
                    }
                    if json {
                        print_json(&Reply::FanoutDiscardPreview {
                            items,
                            confirm: token.clone(),
                        });
                    } else {
                        print!("{}", discards(&items));
                    }
                    if !confirmed(json, "Discard them?", &token)? {
                        return Ok(());
                    }
                    token
                }
            };
            let info = fanout::discard(&mut client, fan, &numbers, &token, deadline());
            show(json, info.map_err(refused)?);
        }
        _ => return Err(usage()),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_attempt_forms() {
        let parsed = |s: &str| {
            let a = parse_attempt(s).unwrap();
            (a.vendor, a.account, a.role)
        };
        let some = |s: &str| Some(s.to_owned());
        assert_eq!(parsed("claude"), ("claude".into(), None, None));
        assert_eq!(
            parsed("codex:trabajo"),
            ("codex".into(), some("trabajo"), None)
        );
        assert_eq!(
            parsed("claude@reviewer"),
            ("claude".into(), None, some("reviewer"))
        );
        assert_eq!(
            parsed("codex:trabajo@reviewer"),
            ("codex".into(), some("trabajo"), some("reviewer"))
        );
        for bad in ["", ":x", "a@", "a:", "@r", "a:@r"] {
            assert!(parse_attempt(bad).is_err(), "{bad}");
        }
    }
}
