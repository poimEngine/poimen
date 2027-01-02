//! Pull requests from the current worktree, through the daemon.
use crate::CliError;
use poimen_protocol::v2::Operation;
use poimen_protocol::v2::Uuid;
use poimen_sdk::{ControlClient, ControlError, git, pulls};
use std::io::{IsTerminal, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn usage() -> CliError {
    CliError::Usage {
        json: false,
        message: "usage: poimen pr show [--remote NAME] [--base BRANCH] [--json]
       poimen pr create [--title TEXT] [--description-file FILE|-] [--draft] [--remote NAME] [--base BRANCH] [--accept RECEIPT]
       poimen pr propose --title TEXT [--description-file FILE|-]
       poimen pr link [URL | --remove URL] [--json]
       poimen pr watch <THREAD_UID> <PR_URL> [--poll-secs N] [--json]
       poimen pr feedback <THREAD_UID> [--poll] [--send KEY] [--auto-send on|off] [--max-auto N] [--json]
Every command accepts --workspace W (default: this panel's, or w1)"
            .into(),
    }
}

fn failed(message: impl Into<String>) -> CliError {
    CliError::Message(message.into())
}

/// These commands are for people, so the reason goes without its code.
fn control_error(e: ControlError) -> CliError {
    match e {
        ControlError::Rejected { message, .. } => failed(message),
        other => failed(other.to_string()),
    }
}

fn soon(seconds: u64) -> Instant {
    Instant::now() + Duration::from_secs(seconds)
}

/// Options in any order, plus at most one plain argument.
#[derive(Default)]
struct Options {
    workspace: Option<String>,
    remote: Option<String>,
    base: Option<String>,
    title: Option<String>,
    description_file: Option<String>,
    remove: Option<String>,
    plain: Option<String>,
    accept: Option<String>,
    json: bool,
    draft: bool,
}

fn options(args: &[String], allowed: &[&str]) -> Result<Options, CliError> {
    let mut found = Options::default();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let slot = match arg.as_str() {
            "--json" if allowed.contains(&"--json") => {
                found.json = true;
                continue;
            }
            "--draft" if allowed.contains(&"--draft") => {
                found.draft = true;
                continue;
            }
            "--workspace" => &mut found.workspace,
            name if name.starts_with("--") && !allowed.contains(&name) => return Err(usage()),
            "--remote" => &mut found.remote,
            "--base" => &mut found.base,
            "--title" => &mut found.title,
            "--description-file" => &mut found.description_file,
            "--remove" => &mut found.remove,
            "--accept" => &mut found.accept,
            plain if allowed.contains(&"URL") && !plain.starts_with('-') => {
                if found.plain.replace(plain.into()).is_some() {
                    return Err(usage());
                }
                continue;
            }
            _ => return Err(usage()),
        };
        let value = args.next().ok_or_else(usage)?;
        if slot.replace(value.clone()).is_some() {
            return Err(usage());
        }
    }
    Ok(found)
}

struct Place {
    client: ControlClient,
    workspace: String,
    worktree: Uuid,
}

/// The worktree around the current directory. An agent only has its own.
fn here(runtime: &Path, workspace: Option<String>) -> Result<Place, CliError> {
    let mut client = ControlClient::connect_until(&poimen_daemon::socket_path(runtime), soon(8))
        .map_err(control_error)?;
    let workspace = workspace
        .or_else(|| std::env::var("POIMEN_WORKSPACE_ID").ok())
        .unwrap_or_else(|| "w1".into());
    let cwd = std::env::current_dir()
        .and_then(|d| d.canonicalize())
        .map_err(|e| failed(format!("cannot read the current directory: {e}")))?;
    let root = client
        .supports("pull_prepare")
        .then(|| git::GitPath::new(cwd.as_os_str().as_bytes()));
    let found = git::open(&mut client, &workspace, root, soon(10)).map_err(control_error)?;
    // A worktree can live inside another one, so the deepest wins.
    let worktree = found
        .into_iter()
        .filter_map(|tree| {
            let path = PathBuf::from(std::ffi::OsString::from_vec(tree.path.bytes()?));
            let path = path.canonicalize().ok()?;
            cwd.starts_with(&path)
                .then(|| (path.components().count(), tree.worktree))
        })
        .max_by_key(|(depth, _)| *depth)
        .map(|(_, id)| id)
        .ok_or_else(|| failed("this directory is not in a Git worktree you can use here"))?;
    Ok(Place {
        client,
        workspace,
        worktree,
    })
}

fn operator_only(place: &Place) -> Result<(), CliError> {
    if place.client.supports("pull_prepare") {
        return Ok(());
    }
    Err(failed(
        "only the operator can do this: run it from a terminal outside Poimen. \
         An agent can suggest the text with `poimen pr propose`",
    ))
}

pub(crate) fn show(draft: &pulls::PullDraft) -> String {
    let mut out = format!(
        "Repository   {}/{}  (remote {})\nBranch       {} -> {}\nCommit       {}\n",
        draft.host, draft.repository, draft.remote, draft.branch, draft.base, draft.head
    );
    out += &format!("Commits      {}\n", draft.commits_total);
    for commit in &draft.commits {
        let short: String = commit.commit.chars().take(9).collect();
        out += &format!("  {short} {}\n", commit.subject);
    }
    let hidden = (draft.commits_total as usize).saturating_sub(draft.commits.len());
    if hidden > 0 {
        out += &format!("  and {hidden} more\n");
    }
    match &draft.proposed_by {
        Some(by) => out += &format!("\nTitle        {}  (proposed by {by})\n", draft.title),
        None => out += &format!("\nTitle        {}\n", draft.title),
    }
    for line in draft.description.lines() {
        out += &format!("  {line}\n");
    }
    out += "\n";
    if let Some(open) = &draft.existing {
        out += &format!("Already open {}\n", open.url);
    }
    for link in &draft.links {
        out += &format!("Linked       {}\n", link.url);
    }
    if draft.uncommitted {
        out += "Warning      the worktree has uncommitted changes, which are not included\n";
    }
    out
}

pub(crate) fn description(file: Option<&str>) -> Result<String, CliError> {
    // One byte over the limit is enough for the daemon to refuse it.
    let limit = pulls::MAX_PULL_DESCRIPTION as u64 + 1;
    let mut text = String::new();
    match file {
        None => return Ok(text),
        Some("-") => std::io::stdin().take(limit).read_to_string(&mut text),
        Some(path) => {
            std::fs::File::open(path).and_then(|f| f.take(limit).read_to_string(&mut text))
        }
    }
    .map_err(|e| failed(format!("cannot read the description: {e}")))?;
    Ok(text)
}

/// Ask on a terminal. Anywhere else, give a receipt to repeat with.
fn confirmed(draft: &pulls::PullDraft, accept: Option<&str>) -> Result<bool, CliError> {
    match accept {
        Some(receipt) if receipt == draft.version => return Ok(true),
        Some(_) => {
            return Err(failed(
                "something changed since that receipt: review it again without --accept",
            ));
        }
        None => {}
    }
    print!("{}", show(draft));
    if draft.existing.is_some() {
        println!("Its title and description will stay as they are.");
    }
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        println!("Nothing was published. To publish it, repeat with:");
        println!("  --accept {}", draft.version);
        return Ok(false);
    }
    let yes = ask("Publish this branch?")?;
    if !yes {
        println!("Nothing was published.");
    }
    Ok(yes)
}

/// A yes or no question, where no is the default.
pub(crate) fn ask(question: &str) -> Result<bool, CliError> {
    print!("{question} [y/N] ");
    let mut answer = String::new();
    std::io::stdout()
        .flush()
        .and_then(|()| std::io::stdin().read_line(&mut answer))
        .map_err(|e| failed(format!("cannot read the answer: {e}")))?;
    Ok(matches!(answer.trim(), "y" | "Y" | "yes"))
}

fn create(runtime: &Path, o: Options) -> Result<(), CliError> {
    let text = match &o.description_file {
        Some(file) => Some(description(Some(file))?),
        None => None,
    };
    let mut at = here(runtime, o.workspace)?;
    operator_only(&at)?;
    let wanted = pulls::Wanted {
        remote: o.remote.as_deref(),
        base: o.base.as_deref(),
        title: o.title.as_deref(),
        description: text.as_deref(),
    };
    let draft = pulls::prepare(&mut at.client, &at.workspace, at.worktree, wanted, soon(45))
        .map_err(control_error)?;
    if !confirmed(&draft, o.accept.as_deref())? {
        return Ok(());
    }
    let request_id = Uuid::now_v7();
    let (client, workspace) = (&mut at.client, &at.workspace);
    let mut state = pulls::publish(client, workspace, &draft, o.draft, request_id, soon(45))
        .map_err(control_error)?;
    while state.phase == pulls::PullPublicationPhase::Running {
        let wait = Operation::PullPublishStatus {
            workspace: workspace.clone(),
            request_id,
            wait_ms: 10_000,
        };
        state = pulls::publication(client, wait, soon(20)).map_err(control_error)?;
    }
    let said = state.output.filter(|said| !said.is_empty());
    match (state.phase, state.link) {
        (pulls::PullPublicationPhase::Published, Some(link)) => {
            println!("{}", link.url);
            Ok(())
        }
        (pulls::PullPublicationPhase::Unknown, _) => Err(failed(
            "it is not known whether the pull request was created. \
             Repeat the command: it finds it if it exists",
        )),
        _ => Err(failed(format!(
            "not published: {}",
            said.as_deref().unwrap_or("cancelled")
        ))),
    }
}

pub(crate) fn run(runtime: &Path, args: &[String]) -> Result<(), CliError> {
    let (command, rest) = args.split_first().ok_or_else(usage)?;
    let json = |value: serde_json::Value| println!("{value}");
    match command.as_str() {
        "show" => {
            let o = options(rest, &["--remote", "--base", "--json"])?;
            let mut at = here(runtime, o.workspace)?;
            operator_only(&at)?;
            let draft = pulls::prepare(
                &mut at.client,
                &at.workspace,
                at.worktree,
                pulls::Wanted {
                    remote: o.remote.as_deref(),
                    base: o.base.as_deref(),
                    ..Default::default()
                },
                soon(45),
            )
            .map_err(control_error)?;
            if o.json {
                json(serde_json::json!(draft));
            } else {
                print!("{}", show(&draft));
            }
        }
        "create" => {
            let allowed = [
                "--title",
                "--description-file",
                "--draft",
                "--remote",
                "--base",
                "--accept",
            ];
            create(runtime, options(rest, &allowed)?)?;
        }
        "propose" => {
            let o = options(rest, &["--title", "--description-file"])?;
            let title = o.title.ok_or_else(usage)?;
            let text = description(o.description_file.as_deref())?;
            let mut at = here(runtime, o.workspace)?;
            pulls::propose(
                &mut at.client,
                &at.workspace,
                at.worktree,
                &title,
                &text,
                soon(10),
            )
            .map_err(control_error)?;
            println!("Proposed. The operator can review it with `poimen pr show`.");
        }
        "link" => {
            let o = options(rest, &["URL", "--remove", "--json"])?;
            if o.plain.is_some() && o.remove.is_some() {
                return Err(usage());
            }
            let mut at = here(runtime, o.workspace)?;
            operator_only(&at)?;
            let links = pulls::links(
                &mut at.client,
                &at.workspace,
                at.worktree,
                o.plain.as_deref(),
                o.remove.as_deref(),
                soon(10),
            )
            .map_err(control_error)?;
            if o.json {
                json(serde_json::json!(links));
            } else {
                links.iter().for_each(|link| println!("{}", link.url));
            }
        }
        "watch" => run_pr_watch(runtime, rest)?,
        "feedback" => run_pr_feedback(runtime, rest)?,
        _ => return Err(usage()),
    }
    Ok(())
}

fn print_feedback_status(
    watch: &poimen_protocol::PrFeedbackWatchInfo,
    data_age_ms: Option<u64>,
    poll_decision: &str,
    items: &[poimen_protocol::PrFeedbackItemInfo],
    as_json: bool,
) -> Result<(), CliError> {
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "watch": watch,
                "data_age_ms": data_age_ms,
                "poll_decision": poll_decision,
                "items": items,
            }))
            .map_err(|e| failed(e.to_string()))?
        );
        return Ok(());
    }
    let age = data_age_ms
        .map(|ms| format!("{}s", ms / 1000))
        .unwrap_or_else(|| "never".into());
    println!(
        "thread={} pr={} state={} age={} poll={} auto_send={} ({}/{})",
        watch.thread_uid,
        watch.pr_url,
        watch.pr_state,
        age,
        poll_decision,
        watch.auto_send,
        watch.auto_sends_used,
        watch.max_auto_sends
    );
    for item in items {
        println!(
            "  [{}] {} ({}) key={} — {}",
            item.status, item.kind, item.source_author, item.dedup_key, item.title
        );
    }
    Ok(())
}

fn run_pr_watch(runtime: &Path, args: &[String]) -> Result<(), CliError> {
    let thread_uid = args.first().ok_or_else(usage)?.clone();
    let pr_url = args.get(1).ok_or_else(usage)?.clone();
    let mut poll_secs: Option<u64> = None;
    let mut as_json = false;
    let mut i = 2;
    while i < args.len() {
        match args[i].as_str() {
            "--poll-secs" => {
                i += 1;
                poll_secs = Some(args.get(i).and_then(|v| v.parse().ok()).ok_or_else(usage)?);
            }
            "--json" => as_json = true,
            _ => return Err(usage()),
        }
        i += 1;
    }
    let mut client = crate::client::DaemonClient::connect(runtime).map_err(failed)?;
    match client
        .call(poimen_protocol::RequestBody::PrFeedbackWatch {
            thread_uid,
            pr_url,
            poll_interval_secs: poll_secs,
        })
        .map_err(failed)?
    {
        poimen_protocol::ResponseBody::PrFeedbackStatus {
            watch,
            data_age_ms,
            poll_decision,
            items,
        } => print_feedback_status(&watch, data_age_ms, &poll_decision, &items, as_json),
        poimen_protocol::ResponseBody::Error { code, message } => {
            Err(failed(format!("{code:?}: {message}")))
        }
        other => Err(failed(format!("unexpected answer: {other:?}"))),
    }
}

fn run_pr_feedback(runtime: &Path, args: &[String]) -> Result<(), CliError> {
    let thread_uid = args.first().ok_or_else(usage)?.clone();
    let mut do_poll = false;
    let mut send_key: Option<String> = None;
    let mut auto_send: Option<bool> = None;
    let mut max_auto: Option<u32> = None;
    let mut as_json = false;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--poll" => do_poll = true,
            "--send" => {
                i += 1;
                send_key = Some(args.get(i).ok_or_else(usage)?.clone());
            }
            "--auto-send" => {
                i += 1;
                auto_send = match args.get(i).map(String::as_str) {
                    Some("on" | "true") => Some(true),
                    Some("off" | "false") => Some(false),
                    _ => return Err(usage()),
                };
            }
            "--max-auto" => {
                i += 1;
                max_auto = Some(args.get(i).and_then(|v| v.parse().ok()).ok_or_else(usage)?);
            }
            "--json" => as_json = true,
            _ => return Err(usage()),
        }
        i += 1;
    }
    let mut client = crate::client::DaemonClient::connect(runtime).map_err(failed)?;
    if let Some(enabled) = auto_send {
        match client
            .call(poimen_protocol::RequestBody::PrFeedbackSetAutoSend {
                thread_uid: thread_uid.clone(),
                enabled,
                max_auto_sends: max_auto,
            })
            .map_err(failed)?
        {
            poimen_protocol::ResponseBody::PrFeedbackStatus {
                watch,
                data_age_ms,
                poll_decision,
                items,
            } => {
                if !do_poll && send_key.is_none() {
                    return print_feedback_status(
                        &watch,
                        data_age_ms,
                        &poll_decision,
                        &items,
                        as_json,
                    );
                }
            }
            poimen_protocol::ResponseBody::Error { code, message } => {
                return Err(failed(format!("{code:?}: {message}")));
            }
            other => return Err(failed(format!("unexpected answer: {other:?}"))),
        }
    }
    if let Some(dedup_key) = send_key {
        match client
            .call(poimen_protocol::RequestBody::PrFeedbackSendDraft {
                thread_uid: thread_uid.clone(),
                dedup_key,
            })
            .map_err(failed)?
        {
            poimen_protocol::ResponseBody::PrFeedbackDraftSent {
                thread_uid,
                dedup_key,
                message_uid,
            } => {
                if as_json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "thread_uid": thread_uid,
                            "dedup_key": dedup_key,
                            "message_uid": message_uid,
                            "status": "sent",
                        }))
                        .map_err(|e| failed(e.to_string()))?
                    );
                } else {
                    println!("sent draft {dedup_key} to thread {thread_uid} as {message_uid}");
                }
                return Ok(());
            }
            poimen_protocol::ResponseBody::Error { code, message } => {
                return Err(failed(format!("{code:?}: {message}")));
            }
            other => return Err(failed(format!("unexpected answer: {other:?}"))),
        }
    }
    let req = if do_poll {
        poimen_protocol::RequestBody::PrFeedbackPoll { thread_uid }
    } else {
        poimen_protocol::RequestBody::PrFeedbackStatus { thread_uid }
    };
    match client.call(req).map_err(failed)? {
        poimen_protocol::ResponseBody::PrFeedbackStatus {
            watch,
            data_age_ms,
            poll_decision,
            items,
        } => print_feedback_status(&watch, data_age_ms, &poll_decision, &items, as_json),
        poimen_protocol::ResponseBody::Error { code, message } => {
            Err(failed(format!("{code:?}: {message}")))
        }
        other => Err(failed(format!("unexpected answer: {other:?}"))),
    }
}
