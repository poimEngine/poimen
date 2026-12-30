use crate::CliError;
use serde_json::{Value, json};
use std::path::Path;

pub fn coordinate(runtime: &Path, args: &[String]) -> Result<(), CliError> {
    let usage = || {
        CliError::Usage{json:true,message:"usage: poimen agent coord <identity|list|capacity|fleet|send|inbox|ack|delegate|remote-status|remote-cancel|deliver|wait|submit|expect|read|waits|cancel|topic-list|topic-create|topic-publish|topic-subscribe|topic-poll|topic-ack|topic-replay|topic-groups|run-checks|task-context|report-blocked|report-done|task-list|task-show|task-update> [--task-id ID] [--state STATE] [--include-archived] [--check-criteria N]... [--uncheck-criteria N]... [--add-subtasks TEXT]... [--toggle-subtasks N]... [--link-pr URL] [--reason TEXT] [--details TEXT] [--summary TEXT] [--target NAME] [--topic NAME] [--group GROUP] [--partitions N] [--max-messages N] [--partition P] [--offset N] [--from-offset N] [--lease-generation N] [--limit N] [--run-uid UUID] [--message-uid UUID] [--key KEY] [--payload TEXT] [--input-revision REV --format text|json|table/v1] [--sha256 HEX] [--kind KIND] [--unread] [--cursor CURSOR] [--message-id ID] [--name NAME --role ROLE --task TEXT [--machine PEER] [--memory-mib MIB]] [--assignment-uid UUID [--reason TEXT]] [--cwd DIR] [--max-output-bytes N] [--command ARG]... [--timeout-ms MS] [--wait-id ID] [-- CMD...]".into()}
    };
    let (raw_op, options) = args.split_first().ok_or_else(usage)?;
    let op = raw_op.replace('-', "_");
    let mut input = json!({"op":op});
    let mut cmd_args: Vec<String> = Vec::new();
    let mut u32_lists: std::collections::BTreeMap<String, Vec<u32>> =
        std::collections::BTreeMap::new();
    let mut str_lists: std::collections::BTreeMap<String, Vec<String>> =
        std::collections::BTreeMap::new();
    let mut i = 0;
    while i < options.len() {
        let flag = &options[i];
        if flag == "--" {
            cmd_args.extend(options[i + 1..].iter().cloned());
            break;
        }
        let field = flag.strip_prefix("--").ok_or_else(usage)?.replace('-', "_");
        if field == "command" {
            let val = options.get(i + 1).ok_or_else(usage)?;
            if cmd_args.is_empty()
                && val.starts_with('[')
                && let Ok(parsed) = serde_json::from_str::<Vec<String>>(val)
            {
                cmd_args = parsed;
                i += 2;
                continue;
            }
            cmd_args.push(val.clone());
            i += 2;
            continue;
        }
        if matches!(
            field.as_str(),
            "check_criteria" | "uncheck_criteria" | "toggle_subtasks"
        ) {
            let raw = options.get(i + 1).ok_or_else(usage)?;
            let entry = u32_lists.entry(field).or_default();
            for part in raw.split(',').filter(|s| !s.trim().is_empty()) {
                entry.push(part.trim().parse::<u32>().map_err(|_| usage())?);
            }
            i += 2;
            continue;
        }
        if field == "add_subtasks" {
            let raw = options.get(i + 1).ok_or_else(usage)?;
            str_lists.entry(field).or_default().push(raw.clone());
            i += 2;
            continue;
        }
        if input.get(&field).is_some() {
            return Err(usage());
        }
        input[&field] = match field.as_str() {
            "unread" | "include_archived" => {
                i += 1;
                Value::Bool(true)
            }
            "timeout_ms" | "partitions" | "max_messages" | "partition" | "limit"
            | "max_output_bytes" => {
                let raw = options.get(i + 1).ok_or_else(usage)?;
                i += 2;
                json!(raw.parse::<u32>().map_err(|_| usage())?)
            }
            "memory_mib" | "offset" | "from_offset" | "lease_generation" => {
                let raw = options.get(i + 1).ok_or_else(usage)?;
                i += 2;
                json!(raw.parse::<u64>().map_err(|_| usage())?)
            }
            _ => {
                let raw = options.get(i + 1).ok_or_else(usage)?;
                i += 2;
                Value::String(raw.clone())
            }
        };
    }
    if !cmd_args.is_empty() {
        input["command"] = json!(cmd_args);
    }
    for (k, v) in u32_lists {
        input[k] = json!(v);
    }
    for (k, v) in str_lists {
        input[k] = json!(v);
    }
    let action = serde_json::from_value(input).map_err(|_| usage())?;
    match poimen_mcp::call(&poimen_daemon::socket_path(runtime), action) {
        Ok(data) => {
            println!("{}", json!({"ok":true,"data":data}));
            Ok(())
        }
        Err(error) => Err(CliError::JsonRuntime {
            code: error["code"].as_str().unwrap_or("internal").into(),
            message: error["message"]
                .as_str()
                .unwrap_or("coordination request rejected")
                .into(),
        }),
    }
}
