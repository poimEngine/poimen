//! Managed patterns use negotiated v2 control. Never fall back to classic
//! launches if the daemon does not understand a managed operation.
use crate::json_cli::{CliError, control_error};
use poimen_daemon::{adapters::read_bundle, controllers::patterns::result_hash};
use poimen_protocol::v2::{Operation, Reply};
use poimen_sdk::ControlClient;
use serde_json::{Value, json};
use std::{
    io::Read,
    path::Path,
    time::{Duration, Instant},
};
use uuid::Uuid;

fn usage() -> CliError {
    CliError::Usage{json:true,message:"usage: poimen pattern start FILE --workspace W --revision REV [--request-id UUIDv7] -- GOAL... | status W RUN | cancel/resume W RUN [--request-id UUIDv7] | output W RUN NODE | submit | consult REF [--request-id UUIDv7]".into()}
}
fn input(message: impl ToString) -> CliError {
    CliError::JsonRuntime {
        code: "invalid_pattern".into(),
        message: message.to_string(),
    }
}
pub(crate) fn request(args: &[String]) -> Result<Uuid, CliError> {
    match args {
        [] => Ok(Uuid::now_v7()),
        [flag, id] if flag == "--request-id" => Uuid::parse_str(id)
            .ok()
            .filter(|v| v.get_version_num() == 7 && v.get_variant() == uuid::Variant::RFC4122)
            .ok_or_else(usage),
        _ => Err(usage()),
    }
}
pub(crate) fn assignment(runtime: &Path) -> Result<Value, CliError> {
    let dir =
        std::env::var_os("POIMEN_SKILLS_DIR").ok_or_else(|| input("requires a managed agent"))?;
    let data = read_bundle(runtime, Path::new(&dir), "FLOW.json").map_err(input)?;
    serde_json::from_slice(&data).map_err(input)
}
fn submit(job: &Value, payload: String) -> Result<Operation, CliError> {
    Ok(Operation::PatternSubmit {
        attempt_uid: serde_json::from_value(job["attempt_uid"].clone()).map_err(input)?,
        input_revision: job["input_revision"].as_str().ok_or_else(usage)?.into(),
        format: job["format"].as_str().ok_or_else(usage)?.into(),
        sha256: result_hash(&payload),
        payload,
    })
}

pub(crate) fn simulate(runtime: &Path) -> Result<(), CliError> {
    let job = assignment(runtime)?;
    let inputs = job["inputs"].as_object().ok_or_else(usage)?;
    let payload = match job["format"].as_str() {
        Some("text") => format!("Simulated output for {}", job["node"]),
        Some("json") => {
            json!({"simulated":true,"node":job["node"],"inputs":inputs.keys().collect::<Vec<_>>()})
                .to_string()
        }
        Some("table/v1") => {
            json!({"reference":"simulated","unit":"ms","rows":[{"name":"example","value":1}]})
                .to_string()
        }
        _ => return Err(usage()),
    };
    send(runtime, submit(&job, payload)?)
}

pub(crate) fn run(runtime: &Path, args: &[String]) -> Result<(), CliError> {
    let op = match args {
        [cmd, file, rest @ ..] if cmd == "start" => {
            let split = rest.iter().position(|v| v == "--").ok_or_else(usage)?;
            let goal = rest[split + 1..].join(" ");
            if goal.trim().is_empty() {
                return Err(usage());
            }
            let flags = &rest[..split];
            let mut workspace: Option<String> = None;
            let mut revision: Option<String> = None;
            let mut req_args: Vec<String> = Vec::new();
            let mut idx = 0;
            while idx < flags.len() {
                let flag = flags[idx].as_str();
                if idx + 1 >= flags.len() {
                    return Err(usage());
                }
                let val = &flags[idx + 1];
                match flag {
                    "--workspace" if workspace.is_none() => workspace = Some(val.clone()),
                    "--revision" if revision.is_none() => revision = Some(val.clone()),
                    "--request-id" if req_args.is_empty() => {
                        req_args.push(flags[idx].clone());
                        req_args.push(val.clone());
                    }
                    _ => return Err(usage()),
                }
                idx += 2;
            }
            let (Some(workspace), Some(revision)) = (workspace, revision) else {
                return Err(usage());
            };
            let cwd = std::env::current_dir()
                .map_err(input)?
                .into_os_string()
                .into_string()
                .map_err(|_| input("invalid cwd"))?;
            Operation::PatternStart {
                request_id: request(&req_args)?,
                workspace,
                cwd,
                flow: poimen_config::catalog::load_reference(file).map_err(input)?,
                input_revision: revision,
                goal,
            }
        }
        [cmd, workspace, uid, rest @ ..]
            if (cmd == "status" && rest.is_empty())
                || matches!(cmd.as_str(), "cancel" | "resume") =>
        {
            let run_uid = uid.parse().map_err(|_| usage())?;
            let request_id = if cmd == "status" {
                Uuid::now_v7()
            } else {
                request(rest)?
            };
            let workspace = workspace.clone();
            let deadline = Instant::now() + Duration::from_secs(30);
            let mut client =
                ControlClient::connect_until(&poimen_daemon::socket_path(runtime), deadline)
                    .map_err(control_error)?;
            let reply = client
                .call_until(
                    Operation::GetResource {
                        workspace: workspace.clone(),
                        uid: run_uid,
                    },
                    deadline,
                )
                .map_err(control_error)?;
            let Reply::Resource { resource } = reply else {
                return Err(usage());
            };
            if resource.kind != "Run" || !resource.spec.contains_key("pattern") {
                return Err(input("not a pattern run"));
            }
            let expected_version = resource.resource_version;
            if cmd == "status" {
                println!(
                    "{}",
                    json!({"run_uid":run_uid,"workspace":workspace,"version":expected_version,
                    "phase":resource.status.phase,"reason":resource.status.reason,"revision":resource.spec["pattern"]["revision"]})
                );
                return Ok(());
            }
            let op = if cmd == "cancel" {
                Operation::Cancel {
                    workspace,
                    run_uid,
                    request_id,
                    expected_version,
                }
            } else {
                Operation::PatternResume {
                    workspace,
                    run_uid,
                    request_id,
                    expected_version,
                }
            };
            let reply = client.call_until(op, deadline).map_err(control_error)?;
            println!("{}", serde_json::to_string(&reply).map_err(input)?);
            return Ok(());
        }
        [cmd, workspace, id, node] if cmd == "output" => Operation::PatternOutput {
            workspace: workspace.clone(),
            run_uid: id.parse().map_err(|_| usage())?,
            node: node.clone(),
        },
        [cmd] if cmd == "submit" => {
            let job = assignment(runtime)?;
            let mut payload = String::new();
            let max = poimen_domain::bus::MAX_MESSAGE_PAYLOAD_BYTES;
            std::io::stdin()
                .lock()
                .take(max as u64 + 1)
                .read_to_string(&mut payload)
                .map_err(input)?;
            if payload.len() > max {
                return Err(input("result exceeds 8192 bytes"));
            }
            submit(&job, payload)?
        }
        [cmd, reference, rest @ ..] if cmd == "consult" => Operation::PatternConsult {
            attempt_uid: serde_json::from_value(assignment(runtime)?["attempt_uid"].clone())
                .map_err(input)?,
            request_id: request(rest)?,
            evidence_ref: reference.clone(),
        },
        _ => return Err(usage()),
    };
    send(runtime, op)
}
pub(crate) fn call(runtime: &Path, op: Operation) -> Result<Reply, CliError> {
    let deadline = Instant::now() + Duration::from_secs(30);
    ControlClient::connect_until(&poimen_daemon::socket_path(runtime), deadline)
        .map_err(control_error)?
        .call_until(op, deadline)
        .map_err(control_error)
}
pub(crate) fn send(runtime: &Path, op: Operation) -> Result<(), CliError> {
    let reply = call(runtime, op)?;
    println!("{}", serde_json::to_string(&reply).map_err(input)?);
    Ok(())
}
