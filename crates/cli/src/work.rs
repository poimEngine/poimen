//! JSON operator commands. All writes go through the negotiated control API.
use crate::{
    CliError,
    json_cli::control_error,
    pattern_control::{self, assignment, call, send},
};
use poimen_protocol::v2::{Operation, Reply, Uuid};
use poimen_sdk::{ControlClient, work::Snapshot};
use serde_json::{Value, json};
use std::{
    path::Path,
    time::{Duration, Instant},
};

fn usage() -> CliError {
    CliError::Usage{json:true,message:"usage: poimen work submit FILE|@NAME --workspace W --revision REV [--request-id UUIDv7] -- GOAL... | list W | show/cancel/resume W RUN | wait W RUN [--timeout-ms N] | result W RUN NODE | ask [--request-id UUIDv7] -- QUESTION... | question W UID [--wait-ms N] | answer W UID [--request-id UUIDv7] -- TEXT...".into()}
}
fn id(s: &str) -> Result<Uuid, CliError> {
    s.parse().map_err(|_| usage())
}
fn text_args(args: &[String]) -> Result<(Uuid, String), CliError> {
    let i = args.iter().position(|v| v == "--").ok_or_else(usage)?;
    let text = args[i + 1..].join(" ");
    if text.trim().is_empty() {
        return Err(usage());
    }
    Ok((
        pattern_control::request(&args[..i]).map_err(|_| usage())?,
        text,
    ))
}

pub(crate) fn run(runtime: &Path, args: &[String]) -> Result<(), CliError> {
    match args {
        [cmd, ..] if matches!(cmd.as_str(), "submit" | "result" | "cancel" | "resume") => {
            let mut translated = args.to_vec();
            translated[0] = match cmd.as_str() {
                "submit" => "start",
                "result" => "output",
                other => other,
            }
            .into();
            pattern_control::run(runtime, &translated).map_err(|e| {
                if matches!(e, CliError::Usage { .. }) {
                    usage()
                } else {
                    e
                }
            })
        }
        [cmd, tail @ ..] if cmd == "ask" => {
            let (request_id, text) = text_args(tail)?;
            let job = assignment(runtime)?;
            let attempt_uid =
                serde_json::from_value(job["attempt_uid"].clone()).map_err(|_| usage())?;
            let result = call(
                runtime,
                Operation::WorkAsk {
                    request_id,
                    attempt_uid,
                    text,
                },
            )?;
            let Reply::Committed {
                uid,
                resource_version,
                ..
            } = result
            else {
                return Err(usage());
            };
            println!(
                "{}",
                json!({"run_uid":uid,"question_uid":request_id,"version":resource_version})
            );
            Ok(())
        }
        [cmd, w, q, tail @ ..] if cmd == "question" => {
            let millis = match tail {
                [] => 0,
                [flag, value] if flag == "--wait-ms" => {
                    value.parse::<u32>().map_err(|_| usage())?
                }
                _ => return Err(usage()),
            };
            read_question(runtime, w, id(q)?, millis)
        }
        [cmd, w, q, tail @ ..] if cmd == "answer" => {
            let (request_id, text) = text_args(tail)?;
            send(
                runtime,
                Operation::WorkAnswer {
                    workspace: w.clone(),
                    question_uid: id(q)?,
                    request_id,
                    text,
                },
            )
        }
        [cmd, w] if cmd == "list" => read(runtime, w, None, None),
        [cmd, w, uid] if cmd == "show" => read(runtime, w, Some(id(uid)?), None),
        [cmd, w, uid, rest @ ..] if cmd == "wait" => {
            let millis = match rest {
                [] => 30_000u32,
                [flag, value] if flag == "--timeout-ms" => value.parse().map_err(|_| usage())?,
                _ => return Err(usage()),
            };
            read(runtime, w, Some(id(uid)?), Some(millis))
        }
        _ => Err(usage()),
    }
}

// Authorize before opening a watch. The second read follows List so an
// answer arriving between the first read and the cursor cannot be missed.
fn read_question(runtime: &Path, workspace: &str, uid: Uuid, millis: u32) -> Result<(), CliError> {
    let until = Instant::now() + Duration::from_millis(u64::from(millis));
    let deadline = || Instant::now() + Duration::from_secs(8);
    let mut client = ControlClient::connect_until(&poimen_daemon::socket_path(runtime), deadline())
        .map_err(control_error)?;
    let get = |client: &mut ControlClient| {
        poimen_sdk::work::question(client, workspace, uid, deadline()).map_err(control_error)
    };
    let mut question = get(&mut client)?;
    if millis > 0 && question.phase == "waiting" {
        let only = Some(question.run_uid);
        let mut snapshot =
            Snapshot::list(&mut client, workspace, only, deadline()).map_err(control_error)?;
        question = get(&mut client)?;
        while question.phase == "waiting" {
            let left = until.saturating_duration_since(Instant::now()).as_millis();
            if left == 0 {
                break;
            }
            if snapshot
                .changed(&mut client, only, Uuid::now_v7(), left.min(15_000) as u32)
                .map_err(control_error)?
            {
                snapshot = Snapshot::list(&mut client, workspace, only, deadline())
                    .map_err(control_error)?;
                question = get(&mut client)?;
            }
        }
    }
    println!("{}", json!(Reply::Question { question }));
    Ok(())
}

fn read(
    runtime: &Path,
    workspace: &str,
    only: Option<Uuid>,
    wait: Option<u32>,
) -> Result<(), CliError> {
    let until = Instant::now() + Duration::from_millis(u64::from(wait.unwrap_or(0)));
    let deadline = || Instant::now() + Duration::from_secs(10);
    let mut client = ControlClient::connect_until(&poimen_daemon::socket_path(runtime), deadline())
        .map_err(control_error)?;
    let mut snapshot =
        Snapshot::list(&mut client, workspace, only, deadline()).map_err(control_error)?;
    let mut timed_out = false;
    if only.is_some() {
        loop {
            let run = snapshot.runs.first().ok_or_else(|| CliError::JsonRuntime {
                code: "not_found".into(),
                message: "unknown managed run in this workspace".into(),
            })?;
            if wait.is_none() || run.needs_attention() || run.finished() {
                break;
            }
            let left = until.saturating_duration_since(Instant::now()).as_millis();
            if left == 0 {
                timed_out = true;
                break;
            }
            if snapshot
                .changed(&mut client, only, Uuid::now_v7(), left.min(15_000) as u32)
                .map_err(control_error)?
            {
                snapshot = Snapshot::list(&mut client, workspace, only, deadline())
                    .map_err(control_error)?;
            }
        }
    }
    let mut runs: Vec<Value> =
        snapshot
            .runs
            .iter()
            .map(|run| {
                let nodes:Vec<_>=run.nodes.iter().map(|n|{
            json!({"name":n.name,"phase":n.phase,"reason":n.reason,"format":n.format})
        }).collect();
                json!({
                    "workspace":workspace,"run_uid":run.uid,"version":run.version,
                    "goal":run.goal,"input_revision":run.revision,
                    "phase":run.phase,"reason":run.reason,"pending":run.pending,
                    "answered":run.answered,"nodes":nodes
                })
            })
            .collect();
    let result = if only.is_some() {
        let mut run = runs.remove(0);
        if wait.is_some() {
            run["timed_out"] = json!(timed_out);
        }
        run
    } else {
        json!({"workspace":workspace,"runs":runs})
    };
    println!("{result}");
    Ok(())
}
