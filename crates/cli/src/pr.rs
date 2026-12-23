//! Pull requests from the current worktree, through the daemon.
use crate::CliError;
use poimen_protocol::v2::Uuid;
use poimen_sdk::{ControlClient, ControlError, git, pulls};
use std::io::Read;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn usage() -> CliError {
    CliError::Usage {
        json: false,
        message: "usage: poimen pr show [--remote NAME] [--base BRANCH] [--json]
       poimen pr propose --title TEXT [--description-file FILE|-]
       poimen pr link [URL | --remove URL] [--json]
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
    json: bool,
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
            "--workspace" => &mut found.workspace,
            name if name.starts_with("--") && !allowed.contains(&name) => return Err(usage()),
            "--remote" => &mut found.remote,
            "--base" => &mut found.base,
            "--title" => &mut found.title,
            "--description-file" => &mut found.description_file,
            "--remove" => &mut found.remove,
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

fn show(draft: &pulls::PullDraft) -> String {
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

fn description(file: Option<&str>) -> Result<String, CliError> {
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
                o.remote.as_deref(),
                o.base.as_deref(),
                soon(45),
            )
            .map_err(control_error)?;
            if o.json {
                json(serde_json::json!(draft));
            } else {
                print!("{}", show(&draft));
            }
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
        _ => return Err(usage()),
    }
    Ok(())
}
