//! Scriptable JSON CLI for the durable partitioned topic bus (`poimen topic ...`, #551).

use crate::client::DaemonClient;
use crate::json_cli::{CliError, connect_daemon, daemon_err, runtime_err};
use poimen_domain::topology::WorkspaceId;
use poimen_protocol::coordination::TopicAction;
use poimen_protocol::{RequestBody, ResponseBody};
use std::path::Path;

const TOPIC_USAGE: &str = "\
usage:
  poimen topic list [--workspace W] [--run UUID]
  poimen topic create <NAME> [--workspace W] [--partitions N] [--max-messages N] [--run UUID] [--owner NAME] [--owner-only]
  poimen topic publish <NAME> [--workspace W] [--key KEY] [--run UUID] [--from SENDER] [--message-uid UUID] <PAYLOAD...>
  poimen topic subscribe <NAME> --consumer NAME [--workspace W] [--group GROUP] [--run UUID]
  poimen topic tail <NAME> [--workspace W] [--partition P] [--limit N] [--run UUID]
  poimen topic replay <NAME> [--workspace W] [--partition P] [--from OFFSET] [--limit N] [--run UUID]
  poimen topic groups <NAME> [--workspace W] [--run UUID]";

fn usage(msg: impl Into<String>) -> CliError {
    CliError::Usage {
        json: true,
        message: msg.into(),
    }
}

fn parse_ws(raw: &str) -> Result<WorkspaceId, CliError> {
    raw.parse::<WorkspaceId>()
        .map_err(|_| usage(format!("invalid workspace {raw:?}")))
}

pub(crate) fn resolve_workspace(
    client: &mut DaemonClient,
    explicit: Option<WorkspaceId>,
) -> Result<WorkspaceId, CliError> {
    if let Some(ws) = explicit {
        return Ok(ws);
    }
    if let Ok(env_ws) = std::env::var("POIMEN_WORKSPACE_ID")
        && let Ok(ws) = env_ws.trim().parse::<WorkspaceId>()
    {
        return Ok(ws);
    }
    match client.call(RequestBody::ListTopology { cursor: None }) {
        Ok(ResponseBody::Topology { entries, .. }) => entries
            .into_iter()
            .find(|e| e.tab.is_none())
            .map(|e| e.workspace)
            .ok_or_else(|| {
                runtime_err(
                    "no_workspace",
                    "no workspace found; create one with `poimen workspace new` or pass --workspace",
                )
            }),
        Ok(ResponseBody::Error { code, message }) => Err(daemon_err(code, &message)),
        Ok(other) => Err(runtime_err(
            "unexpected_response",
            format!("unexpected topology reply: {other:?}"),
        )),
        Err(e) => Err(runtime_err("daemon_error", e)),
    }
}

fn send_topic(client: &mut DaemonClient, action: TopicAction) -> Result<(), CliError> {
    match client.call(RequestBody::Topic { action }) {
        Ok(ResponseBody::Topic { data }) => {
            println!("{data}");
            Ok(())
        }
        Ok(ResponseBody::Error { code, message }) => Err(daemon_err(code, &message)),
        Ok(other) => Err(runtime_err(
            "unexpected_response",
            format!("unexpected topic reply: {other:?}"),
        )),
        Err(e) => Err(runtime_err("daemon_error", e)),
    }
}

fn next_val<'a>(args: &'a [String], i: &mut usize, flag: &str) -> Result<&'a str, CliError> {
    *i += 1;
    args.get(*i)
        .map(String::as_str)
        .ok_or_else(|| usage(format!("{flag} requires a value")))
}

pub(crate) fn run(runtime: &Path, args: &[String]) -> Result<(), CliError> {
    let Some((sub, rest)) = args.split_first() else {
        return Err(usage(TOPIC_USAGE));
    };
    if matches!(sub.as_str(), "-h" | "--help" | "help") {
        println!("{TOPIC_USAGE}");
        return Ok(());
    }
    match sub.as_str() {
        "list" => {
            let mut ws = None;
            let mut run_uid = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--workspace" | "-w" => {
                        ws = Some(parse_ws(next_val(rest, &mut i, "--workspace")?)?)
                    }
                    "--run" => run_uid = Some(next_val(rest, &mut i, "--run")?.to_owned()),
                    other => {
                        return Err(usage(format!(
                            "unexpected argument {other:?}\n{TOPIC_USAGE}"
                        )));
                    }
                }
                i += 1;
            }
            let mut client = connect_daemon(runtime)?;
            send_topic(
                &mut client,
                TopicAction::List {
                    workspace: ws,
                    run_uid,
                },
            )
        }
        "create" => {
            let mut name = None;
            let mut ws = None;
            let mut partitions: u32 = 1;
            let mut max_messages: Option<u32> = None;
            let mut run_uid = None;
            let mut owner = None;
            let mut owner_only = false;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--workspace" | "-w" => {
                        ws = Some(parse_ws(next_val(rest, &mut i, "--workspace")?)?)
                    }
                    "--partitions" | "-p" => {
                        let raw = next_val(rest, &mut i, "--partitions")?;
                        partitions = raw
                            .parse::<u32>()
                            .map_err(|_| usage(format!("invalid --partitions {raw:?}")))?;
                    }
                    "--max-messages" => {
                        let raw = next_val(rest, &mut i, "--max-messages")?;
                        max_messages = Some(
                            raw.parse::<u32>()
                                .map_err(|_| usage(format!("invalid --max-messages {raw:?}")))?,
                        );
                    }
                    "--run" => run_uid = Some(next_val(rest, &mut i, "--run")?.to_owned()),
                    "--owner" => owner = Some(next_val(rest, &mut i, "--owner")?.to_owned()),
                    "--owner-only" => owner_only = true,
                    other if !other.starts_with('-') && name.is_none() => {
                        name = Some(other.to_owned());
                    }
                    other => {
                        return Err(usage(format!(
                            "unexpected argument {other:?}\n{TOPIC_USAGE}"
                        )));
                    }
                }
                i += 1;
            }
            let topic =
                name.ok_or_else(|| usage(format!("topic create requires <NAME>\n{TOPIC_USAGE}")))?;
            let mut client = connect_daemon(runtime)?;
            let workspace = resolve_workspace(&mut client, ws)?;
            send_topic(
                &mut client,
                TopicAction::Create {
                    workspace,
                    topic,
                    partitions,
                    max_messages,
                    run_uid,
                    owner,
                    owner_only,
                },
            )
        }
        "publish" => {
            let mut name = None;
            let mut ws = None;
            let mut key = None;
            let mut run_uid = None;
            let mut sender = None;
            let mut message_uid = None;
            let mut payload_parts = Vec::new();
            let mut i = 0;
            while i < rest.len() {
                if rest[i] == "--" {
                    payload_parts.extend(rest[i + 1..].iter().cloned());
                    break;
                }
                match rest[i].as_str() {
                    "--workspace" | "-w" => {
                        ws = Some(parse_ws(next_val(rest, &mut i, "--workspace")?)?)
                    }
                    "--key" | "-k" => key = Some(next_val(rest, &mut i, "--key")?.to_owned()),
                    "--run" => run_uid = Some(next_val(rest, &mut i, "--run")?.to_owned()),
                    "--from" => sender = Some(next_val(rest, &mut i, "--from")?.to_owned()),
                    "--message-uid" => {
                        message_uid = Some(next_val(rest, &mut i, "--message-uid")?.to_owned())
                    }
                    other if !other.starts_with('-') && name.is_none() => {
                        name = Some(other.to_owned());
                    }
                    other if !other.starts_with('-') => {
                        payload_parts.push(other.to_owned());
                    }
                    other => {
                        return Err(usage(format!(
                            "unexpected argument {other:?}\n{TOPIC_USAGE}"
                        )));
                    }
                }
                i += 1;
            }
            let topic =
                name.ok_or_else(|| usage(format!("topic publish requires <NAME>\n{TOPIC_USAGE}")))?;
            let payload = payload_parts.join(" ");
            if payload.is_empty() {
                return Err(usage(format!(
                    "topic publish requires <PAYLOAD>\n{TOPIC_USAGE}"
                )));
            }
            let mut client = connect_daemon(runtime)?;
            let workspace = resolve_workspace(&mut client, ws)?;
            send_topic(
                &mut client,
                TopicAction::Publish {
                    workspace,
                    topic,
                    run_uid,
                    sender,
                    key,
                    payload,
                    message_uid,
                },
            )
        }
        "subscribe" => {
            let mut name = None;
            let mut ws = None;
            let mut consumer = None;
            let mut group = None;
            let mut run_uid = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--workspace" | "-w" => {
                        ws = Some(parse_ws(next_val(rest, &mut i, "--workspace")?)?)
                    }
                    "--consumer" => {
                        consumer = Some(next_val(rest, &mut i, "--consumer")?.to_owned())
                    }
                    "--group" | "-g" => group = Some(next_val(rest, &mut i, "--group")?.to_owned()),
                    "--run" => run_uid = Some(next_val(rest, &mut i, "--run")?.to_owned()),
                    other if !other.starts_with('-') && name.is_none() => {
                        name = Some(other.to_owned());
                    }
                    other => {
                        return Err(usage(format!(
                            "unexpected argument {other:?}\n{TOPIC_USAGE}"
                        )));
                    }
                }
                i += 1;
            }
            let topic = name
                .ok_or_else(|| usage(format!("topic subscribe requires <NAME>\n{TOPIC_USAGE}")))?;
            let consumer = consumer
                .or_else(|| {
                    std::env::var("POIMEN_AGENT_NAME")
                        .ok()
                        .filter(|s| !s.is_empty())
                })
                .ok_or_else(|| {
                    usage(format!(
                        "topic subscribe requires --consumer <NAME>\n{TOPIC_USAGE}"
                    ))
                })?;
            let mut client = connect_daemon(runtime)?;
            let workspace = resolve_workspace(&mut client, ws)?;
            send_topic(
                &mut client,
                TopicAction::Subscribe {
                    workspace,
                    topic,
                    run_uid,
                    consumer,
                    group,
                },
            )
        }
        "tail" => {
            let mut name = None;
            let mut ws = None;
            let mut partition = None;
            let mut limit = None;
            let mut run_uid = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--workspace" | "-w" => {
                        ws = Some(parse_ws(next_val(rest, &mut i, "--workspace")?)?)
                    }
                    "--partition" | "-p" => {
                        let raw = next_val(rest, &mut i, "--partition")?;
                        partition = Some(
                            raw.parse::<u32>()
                                .map_err(|_| usage(format!("invalid --partition {raw:?}")))?,
                        );
                    }
                    "--limit" | "-n" => {
                        let raw = next_val(rest, &mut i, "--limit")?;
                        limit = Some(
                            raw.parse::<u32>()
                                .map_err(|_| usage(format!("invalid --limit {raw:?}")))?,
                        );
                    }
                    "--run" => run_uid = Some(next_val(rest, &mut i, "--run")?.to_owned()),
                    other if !other.starts_with('-') && name.is_none() => {
                        name = Some(other.to_owned());
                    }
                    other => {
                        return Err(usage(format!(
                            "unexpected argument {other:?}\n{TOPIC_USAGE}"
                        )));
                    }
                }
                i += 1;
            }
            let topic =
                name.ok_or_else(|| usage(format!("topic tail requires <NAME>\n{TOPIC_USAGE}")))?;
            let mut client = connect_daemon(runtime)?;
            let workspace = resolve_workspace(&mut client, ws)?;
            send_topic(
                &mut client,
                TopicAction::Tail {
                    workspace,
                    topic,
                    run_uid,
                    partition,
                    limit,
                },
            )
        }
        "replay" => {
            let mut name = None;
            let mut ws = None;
            let mut partition = None;
            let mut from_offset: u64 = 1;
            let mut limit = None;
            let mut run_uid = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--workspace" | "-w" => {
                        ws = Some(parse_ws(next_val(rest, &mut i, "--workspace")?)?)
                    }
                    "--partition" | "-p" => {
                        let raw = next_val(rest, &mut i, "--partition")?;
                        partition = Some(
                            raw.parse::<u32>()
                                .map_err(|_| usage(format!("invalid --partition {raw:?}")))?,
                        );
                    }
                    "--from" => {
                        let raw = next_val(rest, &mut i, "--from")?;
                        from_offset = raw
                            .parse::<u64>()
                            .map_err(|_| usage(format!("invalid --from {raw:?}")))?;
                    }
                    "--limit" | "-n" => {
                        let raw = next_val(rest, &mut i, "--limit")?;
                        limit = Some(
                            raw.parse::<u32>()
                                .map_err(|_| usage(format!("invalid --limit {raw:?}")))?,
                        );
                    }
                    "--run" => run_uid = Some(next_val(rest, &mut i, "--run")?.to_owned()),
                    other if !other.starts_with('-') && name.is_none() => {
                        name = Some(other.to_owned());
                    }
                    other => {
                        return Err(usage(format!(
                            "unexpected argument {other:?}\n{TOPIC_USAGE}"
                        )));
                    }
                }
                i += 1;
            }
            let topic =
                name.ok_or_else(|| usage(format!("topic replay requires <NAME>\n{TOPIC_USAGE}")))?;
            let mut client = connect_daemon(runtime)?;
            let workspace = resolve_workspace(&mut client, ws)?;
            send_topic(
                &mut client,
                TopicAction::Replay {
                    workspace,
                    topic,
                    run_uid,
                    partition,
                    from_offset,
                    limit,
                },
            )
        }
        "groups" => {
            let mut name = None;
            let mut ws = None;
            let mut run_uid = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--workspace" | "-w" => {
                        ws = Some(parse_ws(next_val(rest, &mut i, "--workspace")?)?)
                    }
                    "--run" => run_uid = Some(next_val(rest, &mut i, "--run")?.to_owned()),
                    other if !other.starts_with('-') && name.is_none() => {
                        name = Some(other.to_owned());
                    }
                    other => {
                        return Err(usage(format!(
                            "unexpected argument {other:?}\n{TOPIC_USAGE}"
                        )));
                    }
                }
                i += 1;
            }
            let topic =
                name.ok_or_else(|| usage(format!("topic groups requires <NAME>\n{TOPIC_USAGE}")))?;
            let mut client = connect_daemon(runtime)?;
            let workspace = resolve_workspace(&mut client, ws)?;
            send_topic(
                &mut client,
                TopicAction::Groups {
                    workspace,
                    topic,
                    run_uid,
                },
            )
        }
        other => Err(usage(format!(
            "unknown topic subcommand {other:?}\n{TOPIC_USAGE}"
        ))),
    }
}
