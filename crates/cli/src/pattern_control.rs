//! Managed patterns use negotiated v2 control. Never fall back to classic
//! launches if the daemon does not understand a managed operation.
use crate::json_cli::{CliError, control_error};
use poimen_daemon::{adapters::read_bundle, controllers::patterns::result_hash};
use poimen_protocol::v2::{Operation, Reply};
use poimen_sdk::{
    ControlClient,
    library::{FlowLaunch, LaunchOptions, Scope},
};
use serde_json::{Value, json};
use std::{
    io::Read,
    path::Path,
    time::{Duration, Instant},
};
use uuid::Uuid;

fn usage() -> CliError {
    CliError::Usage{json:true,message:"usage: poimen pattern start FILE|@NAME --workspace W --revision REV [--request-id UUIDv7] [--task UID] [--source-revision UUID] [--preview | --review DIGEST] -- GOAL... | status W RUN | cancel/resume W RUN [--request-id UUIDv7] | output W RUN NODE | submit | consult REF [--request-id UUIDv7]".into()}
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

pub(crate) struct StoredRun {
    pub workspace: String,
    pub cwd: String,
    pub goal: String,
    pub task_uid: Option<String>,
    pub input_revision: String,
    pub revision: Option<Uuid>,
    pub request_id: Uuid,
    pub options: LaunchOptions,
}

impl StoredRun {
    pub(crate) fn plan(
        self,
        runtime: &Path,
        pattern: &poimen_config::patterns::ResolvedPattern,
    ) -> Result<(FlowLaunch, ControlClient), CliError> {
        use poimen_config::patterns::PatternTier;
        let scope = match pattern.tier {
            PatternTier::Project => Scope::Project {
                root: self.cwd.clone(),
            },
            PatternTier::User => Scope::User,
            PatternTier::Builtin => Scope::Bundled,
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut client =
            ControlClient::connect_until(&poimen_daemon::socket_path(runtime), deadline)
                .map_err(control_error)?;
        let head = client
            .flow_head_until(&self.workspace, &scope, &pattern.name, deadline)
            .map_err(control_error)?;
        Ok((
            FlowLaunch {
                workspace: self.workspace,
                cwd: self.cwd,
                revision: self.revision.unwrap_or(head.revision),
                id: head.id,
                scope,
                request_id: self.request_id,
                options: self.options,
                goal: self.goal,
                task_uid: self.task_uid,
                input_revision: self.input_revision,
            },
            client,
        ))
    }
}

pub(crate) fn print_review(plan: &FlowLaunch, client: &mut ControlClient) -> Result<(), CliError> {
    let mut review = plan
        .review(client, Instant::now() + Duration::from_secs(30))
        .map_err(control_error)?;
    let meta = json!({"workspace":plan.workspace,"scope":plan.scope,"id":plan.id,
        "revision":plan.revision,"request_id":plan.request_id,"input_revision":plan.input_revision,"task_uid":plan.task_uid,"goal":plan.goal,"cwd":plan.cwd,"options":plan.options});
    let details = review.as_object_mut().ok_or_else(usage)?;
    details.extend(meta.as_object().expect("JSON object").clone());
    println!("{review}");
    Ok(())
}

pub(crate) fn run(runtime: &Path, args: &[String]) -> Result<(), CliError> {
    let op = match args {
        [cmd, file, rest @ ..] if cmd == "start" => {
            let split = rest.iter().position(|v| v == "--").ok_or_else(usage)?;
            let goal = rest[split + 1..].join(" ");

            let flags = &rest[..split];
            let mut workspace: Option<String> = None;
            let mut revision: Option<String> = None;
            let mut req_args: Vec<String> = Vec::new();
            let mut preview = false;
            let mut reviewed = None;
            let mut source_revision = None;
            let mut task = None;
            let mut idx = 0;
            while idx < flags.len() {
                let flag = flags[idx].as_str();
                if flag == "--preview" && !preview {
                    preview = true;
                    idx += 1;
                    continue;
                }
                if idx + 1 >= flags.len() {
                    return Err(usage());
                }
                let val = &flags[idx + 1];
                match flag {
                    "--workspace" if workspace.is_none() => workspace = Some(val.clone()),
                    "--task" if task.is_none() => task = Some(val.clone()),
                    "--review" if reviewed.is_none() => reviewed = Some(val.clone()),
                    "--source-revision" if source_revision.is_none() => {
                        source_revision = Some(val.parse().map_err(|_| usage())?)
                    }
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
            if goal.trim().is_empty() && task.is_none() {
                return Err(usage());
            }
            let root = poimen_config::config_root(
                std::env::var_os("XDG_CONFIG_HOME").as_deref(),
                std::env::var_os("HOME").as_deref(),
            )
            .map_err(input)?;
            let pattern = poimen_config::patterns::resolve_pattern(&root, Path::new(&cwd), file)
                .map_err(input)?;
            if !pattern.layers.is_empty() {
                let (plan, mut client) = StoredRun {
                    workspace,
                    cwd,
                    goal,
                    task_uid: task,
                    revision: source_revision,
                    input_revision: revision,
                    request_id: request(&req_args)?,
                    options: Default::default(),
                }
                .plan(runtime, &pattern)?;
                if preview {
                    return print_review(&plan, &mut client);
                }
                if reviewed.is_none()
                    && (pattern.flow.is_event_driven()
                        || pattern.flow.version == poimen_domain::flow::VERSION_V3)
                {
                    return Err(input(
                        "preview the flow with --preview and supply --review DIGEST",
                    ));
                }
                let (uid, resource_version, generation) = plan
                    .start(
                        &mut client,
                        reviewed,
                        Instant::now() + Duration::from_secs(60),
                    )
                    .map_err(control_error)?;
                println!(
                    "{}",
                    json!({"type":"committed","uid":uid,"resource_version":resource_version,"generation":generation})
                );
                return Ok(());
            }
            if preview || task.is_some() || reviewed.is_some() || source_revision.is_some() {
                return Err(input(
                    "review and task options require a saved pattern name",
                ));
            }
            let flow = pattern.flow;
            flow.require_supported_version(poimen_domain::flow::VERSION_V2)
                .map_err(input)?;
            Operation::PatternStart {
                request_id: request(&req_args)?,
                workspace,
                cwd,
                flow,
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
            let cancel = cmd == "cancel";
            let reply = send_current(
                &mut client,
                expected_version,
                |client, version| {
                    client.call_until(
                        if cancel {
                            Operation::Cancel {
                                workspace: workspace.clone(),
                                run_uid,
                                request_id,
                                expected_version: version,
                            }
                        } else {
                            Operation::PatternResume {
                                workspace: workspace.clone(),
                                run_uid,
                                request_id,
                                expected_version: version,
                            }
                        },
                        deadline,
                    )
                },
                |client| match client
                    .call_until(
                        Operation::GetResource {
                            workspace: workspace.clone(),
                            uid: run_uid,
                        },
                        deadline,
                    )
                    .map_err(control_error)?
                {
                    Reply::Resource { resource } => Ok(resource.resource_version),
                    _ => Err(usage()),
                },
            )?;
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
/// How many times a command is sent again after the run moved on between reading its version and
/// the command arriving.
const CONFLICT_RETRIES: usize = 5;

/// Send a command for a run at `version`. The operator names no version (the command reads it just
/// before), so a `conflict` only says the run advanced in that gap, as a running pattern does all
/// the time: read the version again and send again, a few times, with the same request id.
/// Any other answer, or a conflict that keeps coming, is the result.
fn send_current<C, R>(
    client: &mut C,
    mut version: u64,
    mut send: impl FnMut(&mut C, u64) -> Result<R, poimen_sdk::ControlError>,
    mut read: impl FnMut(&mut C) -> Result<u64, CliError>,
) -> Result<R, CliError> {
    for _ in 0..CONFLICT_RETRIES {
        match send(client, version) {
            Err(poimen_sdk::ControlError::Rejected { code, .. }) if code == "conflict" => {
                version = read(client)?;
            }
            other => return other.map_err(control_error),
        }
    }
    send(client, version).map_err(control_error)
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

#[cfg(test)]
mod tests {
    use super::*;
    use poimen_sdk::ControlError;

    fn conflict() -> ControlError {
        ControlError::Rejected {
            code: "conflict".into(),
            message: "read the current version before retrying".into(),
        }
    }

    /// A run whose version moves `moves` times before the command lands.
    struct Run {
        version: u64,
        moves: u64,
        sent: Vec<u64>,
        reads: usize,
    }

    fn drive(run: &mut Run, first: u64) -> Result<u64, CliError> {
        send_current(
            run,
            first,
            |run, v| {
                run.sent.push(v);
                if run.moves > 0 {
                    run.moves -= 1;
                    run.version += 1;
                    return Err(conflict());
                }
                if v == run.version {
                    Ok(v)
                } else {
                    Err(conflict())
                }
            },
            |run| {
                run.reads += 1;
                Ok(run.version)
            },
        )
    }

    #[test]
    fn a_run_that_moved_in_the_gap_gets_the_command_with_its_new_version() {
        let mut run = Run {
            version: 7,
            moves: 2,
            sent: vec![],
            reads: 0,
        };
        assert_eq!(drive(&mut run, 7).unwrap(), 9);
        assert_eq!(run.sent, [7, 8, 9]);
        assert_eq!(run.reads, 2);
    }

    #[test]
    fn a_command_that_lands_at_once_is_sent_once() {
        let mut run = Run {
            version: 3,
            moves: 0,
            sent: vec![],
            reads: 0,
        };
        assert_eq!(drive(&mut run, 3).unwrap(), 3);
        assert_eq!((run.sent.len(), run.reads), (1, 0));
    }

    #[test]
    fn a_conflict_that_never_ends_is_the_answer_after_a_few_tries() {
        let mut run = Run {
            version: 1,
            moves: u64::MAX,
            sent: vec![],
            reads: 0,
        };
        assert!(drive(&mut run, 1).is_err());
        assert_eq!(run.sent.len(), CONFLICT_RETRIES + 1);
    }

    #[test]
    fn any_other_refusal_is_not_sent_again() {
        let mut sent = 0;
        let r: Result<(), _> = send_current(
            &mut sent,
            1,
            |sent, _| {
                *sent += 1;
                Err(ControlError::Rejected {
                    code: "forbidden".into(),
                    message: String::new(),
                })
            },
            |_| Ok(1),
        );
        assert!(r.is_err());
        assert_eq!(sent, 1);
    }
}
