//! CLI for persistent workspace backlog tasks (`poimen task ...`, #555).
//! Independent from the `:tasks` process/validation monitor.

use crate::json_cli::{CliError, connect_daemon, daemon_err, runtime_err};
use poimen_domain::topology::WorkspaceId;
use poimen_protocol::{RequestBody, ResponseBody, coordination::TaskAction};
use std::path::Path;

fn usage(msg: &str) -> CliError {
    CliError::Usage {
        json: true,
        message: msg.into(),
    }
}

fn parse_u32(raw: &str, flag: &str) -> Result<u32, CliError> {
    raw.parse::<u32>().map_err(|_| {
        usage(&format!(
            "invalid {flag} value {raw:?}: expected positive integer"
        ))
    })
}

fn next_val<'a>(args: &'a [String], i: &mut usize, flag: &str) -> Result<&'a String, CliError> {
    let val = args
        .get(*i + 1)
        .ok_or_else(|| usage(&format!("{flag} requires a value")))?;
    *i += 2;
    Ok(val)
}

pub fn run(runtime: &Path, args: &[String]) -> Result<(), CliError> {
    let help =
        "usage: poimen task <new|list|show|edit|import|archive|restore|delete> ... [--workspace W]";
    let Some((sub, rest)) = args.split_first() else {
        return Err(usage(help));
    };

    let mut workspace_override: Option<WorkspaceId> = None;
    let action = match sub.as_str() {
        "list" => {
            let mut state = None;
            let mut include_archived = false;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--workspace" => {
                        let v = next_val(rest, &mut i, "--workspace")?;
                        workspace_override =
                            Some(v.parse().map_err(|_| usage("invalid --workspace"))?);
                    }
                    "--state" => {
                        state = Some(next_val(rest, &mut i, "--state")?.clone());
                    }
                    "--archived" | "--include-archived" => {
                        include_archived = true;
                        i += 1;
                    }
                    other => {
                        return Err(usage(&format!("unknown task list option {other:?}")));
                    }
                }
            }
            TaskAction::List {
                state,
                include_archived,
            }
        }
        "show" | "archive" | "restore" | "delete" => {
            let mut id: Option<String> = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--workspace" => {
                        let v = next_val(rest, &mut i, "--workspace")?;
                        workspace_override =
                            Some(v.parse().map_err(|_| usage("invalid --workspace"))?);
                    }
                    other if other.starts_with('-') => {
                        return Err(usage(&format!("unknown task {sub} option {other:?}")));
                    }
                    other => {
                        if id.is_some() {
                            return Err(usage(help));
                        }
                        id = Some(other.to_owned());
                        i += 1;
                    }
                }
            }
            let id = id.ok_or_else(|| usage(&format!("poimen task {sub} <ID> [--workspace W]")))?;
            match sub.as_str() {
                "show" => TaskAction::Show { id },
                "archive" => TaskAction::Archive { id, archived: true },
                "restore" => TaskAction::Archive {
                    id,
                    archived: false,
                },
                "delete" => TaskAction::Delete { id },
                _ => unreachable!(),
            }
        }
        "import" => {
            let mut issue_url: Option<String> = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--workspace" => {
                        let v = next_val(rest, &mut i, "--workspace")?;
                        workspace_override =
                            Some(v.parse().map_err(|_| usage("invalid --workspace"))?);
                    }
                    other if other.starts_with('-') => {
                        return Err(usage(&format!("unknown task import option {other:?}")));
                    }
                    other => {
                        if issue_url.is_some() {
                            return Err(usage("poimen task import <ISSUE_URL> [--workspace W]"));
                        }
                        issue_url = Some(other.to_owned());
                        i += 1;
                    }
                }
            }
            let issue_url =
                issue_url.ok_or_else(|| usage("poimen task import <ISSUE_URL> [--workspace W]"))?;
            TaskAction::Import { issue_url }
        }
        "new" => {
            let mut positional = Vec::new();
            let mut title: Option<String> = None;
            let mut spec: Option<String> = None;
            let mut criteria = Vec::new();
            let mut subtasks = Vec::new();
            let mut thread_uids = Vec::new();
            let mut pr_links = Vec::new();
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--workspace" => {
                        let v = next_val(rest, &mut i, "--workspace")?;
                        workspace_override =
                            Some(v.parse().map_err(|_| usage("invalid --workspace"))?);
                    }
                    "--title" => title = Some(next_val(rest, &mut i, "--title")?.clone()),
                    "--spec" => spec = Some(next_val(rest, &mut i, "--spec")?.clone()),
                    "--criteria" | "--criterion" => {
                        criteria.push(next_val(rest, &mut i, "--criteria")?.clone());
                    }
                    "--subtask" => {
                        subtasks.push(next_val(rest, &mut i, "--subtask")?.clone());
                    }
                    "--thread" | "--link-thread" => {
                        thread_uids.push(next_val(rest, &mut i, "--thread")?.clone());
                    }
                    "--pr" | "--link-pr" => {
                        pr_links.push(next_val(rest, &mut i, "--pr")?.clone());
                    }
                    other if other.starts_with('-') => {
                        return Err(usage(&format!("unknown task new option {other:?}")));
                    }
                    other => {
                        positional.push(other.to_owned());
                        i += 1;
                    }
                }
            }
            let mut pos = positional.into_iter();
            let title = title.or_else(|| pos.next()).ok_or_else(|| {
                usage("poimen task new <TITLE> [--spec TEXT] [--criteria TEXT]... [--subtask TEXT]... [--workspace W]")
            })?;
            let spec = spec.or_else(|| pos.next()).unwrap_or_default();
            if let Some(extra_criteria) = pos.next() {
                criteria.push(extra_criteria);
            }
            if pos.next().is_some() {
                return Err(usage(help));
            }
            TaskAction::Create {
                title,
                spec,
                criteria,
                subtasks,
                thread_uids,
                pr_links,
            }
        }
        "edit" => {
            let mut id: Option<String> = None;
            let mut title = None;
            let mut spec = None;
            let mut criteria: Option<Vec<String>> = None;
            let mut check_criteria = Vec::new();
            let mut uncheck_criteria = Vec::new();
            let mut add_subtasks = Vec::new();
            let mut toggle_subtasks = Vec::new();
            let mut remove_subtasks = Vec::new();
            let mut state = None;
            let mut reason = None;
            let mut link_threads = Vec::new();
            let mut link_prs = Vec::new();
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--workspace" => {
                        let v = next_val(rest, &mut i, "--workspace")?;
                        workspace_override =
                            Some(v.parse().map_err(|_| usage("invalid --workspace"))?);
                    }
                    "--title" => title = Some(next_val(rest, &mut i, "--title")?.clone()),
                    "--spec" => spec = Some(next_val(rest, &mut i, "--spec")?.clone()),
                    "--criteria" | "--criterion" => {
                        criteria
                            .get_or_insert_with(Vec::new)
                            .push(next_val(rest, &mut i, "--criteria")?.clone());
                    }
                    "--check-criterion" => {
                        let v = next_val(rest, &mut i, "--check-criterion")?;
                        check_criteria.push(parse_u32(v, "--check-criterion")?);
                    }
                    "--uncheck-criterion" => {
                        let v = next_val(rest, &mut i, "--uncheck-criterion")?;
                        uncheck_criteria.push(parse_u32(v, "--uncheck-criterion")?);
                    }
                    "--add-subtask" | "--subtask" => {
                        add_subtasks.push(next_val(rest, &mut i, "--add-subtask")?.clone());
                    }
                    "--toggle-subtask" => {
                        let v = next_val(rest, &mut i, "--toggle-subtask")?;
                        toggle_subtasks.push(parse_u32(v, "--toggle-subtask")?);
                    }
                    "--remove-subtask" => {
                        let v = next_val(rest, &mut i, "--remove-subtask")?;
                        remove_subtasks.push(parse_u32(v, "--remove-subtask")?);
                    }
                    "--state" => state = Some(next_val(rest, &mut i, "--state")?.clone()),
                    "--reason" => reason = Some(next_val(rest, &mut i, "--reason")?.clone()),
                    "--link-thread" | "--thread" => {
                        link_threads.push(next_val(rest, &mut i, "--link-thread")?.clone());
                    }
                    "--link-pr" | "--pr" => {
                        link_prs.push(next_val(rest, &mut i, "--link-pr")?.clone());
                    }
                    other if other.starts_with('-') => {
                        return Err(usage(&format!("unknown task edit option {other:?}")));
                    }
                    other => {
                        if id.is_some() {
                            return Err(usage(
                                "poimen task edit <ID> [--title ...] [--spec ...] [--check-criterion N] [--state ...]",
                            ));
                        }
                        id = Some(other.to_owned());
                        i += 1;
                    }
                }
            }
            let id = id.ok_or_else(|| usage("poimen task edit <ID> [OPTIONS]"))?;
            TaskAction::Edit {
                id,
                title,
                spec,
                criteria,
                check_criteria,
                uncheck_criteria,
                add_subtasks,
                toggle_subtasks,
                remove_subtasks,
                state,
                reason,
                link_threads,
                link_prs,
            }
        }
        _ => return Err(usage(help)),
    };

    let mut client = connect_daemon(runtime)?;
    let workspace = crate::topic::resolve_workspace(&mut client, workspace_override)?;
    match client.call(RequestBody::Backlog {
        workspace,
        action: Box::new(action),
    }) {
        Ok(ResponseBody::Backlog { data }) => {
            println!("{data}");
            Ok(())
        }
        Ok(ResponseBody::Error { code, message }) => Err(daemon_err(code, &message)),
        Ok(_) => Err(runtime_err("unexpected_response", "expected backlog")),
        Err(e) => Err(runtime_err("daemon_error", e)),
    }
}
