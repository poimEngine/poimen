use poimen_sdk::{PoimenClient, WorkspaceId, capacity::*};
use std::path::Path;
use uuid::Uuid;

const HELP:&str="usage: poimen mesh capacity preview|submit WORKSPACE [--request-id UUID] --policy NAME --provider NAME --role NAME --name NAME --memory-mib MIB --task TEXT [--duration-secs N] [--priority 0..9] [--cpu-millis N] [--disk-bytes N] [--gpu] [--json|--tui]
       poimen mesh capacity show|cancel|watch WORKSPACE UUID [--json]";

pub(super) fn run(runtime: &Path, args: &[String]) -> Result<(), String> {
    let [op, ws, rest @ ..] = args else {
        return Err(HELP.into());
    };
    let workspace = ws.parse::<WorkspaceId>().map_err(|_| HELP)?;
    let mut json = false;
    let mut tui = op == "watch";
    let action = match op.as_str() {
        "show" | "watch" | "cancel" => {
            let Some(id) = rest.first() else {
                return Err(HELP.into());
            };
            let request_id = id.parse::<Uuid>().map_err(|_| HELP)?;
            match &rest[1..] {
                [] => {}
                [s] if s == "--json" && !tui => json = true,
                _ => return Err(HELP.into()),
            }
            if op == "cancel" {
                TaskAction::Cancel { request_id }
            } else {
                TaskAction::Show { request_id }
            }
        }
        "preview" | "submit" => {
            let mut spec = TaskSpec {
                name: String::new(),
                policy: String::new(),
                requirements: Requirements {
                    role: String::new(),
                    provider: String::new(),
                    cpu_millis: None,
                    disk_bytes: None,
                    gpu: false,
                },
                memory_mib: 0,
                duration_secs: 300,
                priority: 0,
                prompt: String::new(),
            };
            let mut id = None;
            let mut it = rest.iter();
            while let Some(flag) = it.next() {
                let mut value = || it.next().ok_or(HELP);
                match flag.as_str() {
                    "--json" => json = true,
                    "--tui" => tui = true,
                    "--gpu" => spec.requirements.gpu = true,
                    "--role" => spec.requirements.role = value()?.clone(),
                    "--name" => spec.name = value()?.clone(),
                    "--policy" => spec.policy = value()?.clone(),
                    "--provider" => spec.requirements.provider = value()?.clone(),
                    "--task" => spec.prompt = value()?.clone(),
                    "--memory-mib" => spec.memory_mib = value()?.parse().map_err(|_| HELP)?,
                    "--duration-secs" => spec.duration_secs = value()?.parse().map_err(|_| HELP)?,
                    "--priority" => spec.priority = value()?.parse().map_err(|_| HELP)?,
                    "--cpu-millis" => {
                        spec.requirements.cpu_millis = Some(value()?.parse().map_err(|_| HELP)?)
                    }
                    "--disk-bytes" => {
                        spec.requirements.disk_bytes = Some(value()?.parse().map_err(|_| HELP)?)
                    }
                    "--request-id" => id = Some(value()?.parse().map_err(|_| HELP)?),
                    _ => return Err(HELP.into()),
                }
            }
            if json && tui {
                return Err(HELP.into());
            }
            if op == "submit" {
                TaskAction::Submit {
                    request_id: id.ok_or("submit requires --request-id UUID for safe retries")?,
                    spec,
                }
            } else {
                TaskAction::Preview { spec }
            }
        }
        _ => return Err(HELP.into()),
    };
    let socket = poimen_daemon::socket_path(runtime);
    let task = PoimenClient::connect(&socket)
        .and_then(|mut c| c.capacity_task(workspace, action))
        .map_err(|e| e.to_string())?;
    if tui {
        return poimen_tui::capacity::watch(&socket, workspace, task, op == "preview");
    }
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&task).map_err(|e| e.to_string())?
        )
    } else {
        println!(
            "{}",
            poimen_tui::capacity::lines(&task, op == "preview").join("\n")
        )
    }
    Ok(())
}
