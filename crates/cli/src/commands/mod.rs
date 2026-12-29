use crate::CliError;
use serde_json::{Value, json};
use std::path::Path;

pub fn coordinate(runtime: &Path, args: &[String]) -> Result<(), CliError> {
    let usage = || {
        CliError::Usage{json:true,message:"usage: poimen agent coord <identity|list|capacity|fleet|send|inbox|ack|delegate|remote-status|remote-cancel|deliver|wait|submit|expect|read|waits|cancel|topic-list|topic-create|topic-publish|topic-subscribe|topic-poll|topic-ack|topic-replay|topic-groups> [--target NAME] [--topic NAME] [--group GROUP] [--partitions N] [--max-messages N] [--partition P] [--offset N] [--from-offset N] [--lease-generation N] [--limit N] [--run-uid UUID] [--message-uid UUID] [--key KEY] [--payload TEXT] [--input-revision REV --format text|json|table/v1] [--sha256 HEX] [--kind KIND] [--unread] [--cursor CURSOR] [--message-id ID] [--name NAME --role ROLE --task TEXT [--machine PEER] [--memory-mib MIB]] [--assignment-uid UUID [--reason TEXT]] [--timeout-ms 0..3000] [--wait-id ID]".into()}
    };
    let (raw_op, options) = args.split_first().ok_or_else(usage)?;
    let op = raw_op.replace('-', "_");
    let mut input = json!({"op":op});
    let mut options = options.iter();
    while let Some(flag) = options.next() {
        let field = flag.strip_prefix("--").ok_or_else(usage)?.replace('-', "_");
        if input.get(&field).is_some() {
            return Err(usage());
        }
        input[&field] = match field.as_str() {
            "unread" => Value::Bool(true),
            "timeout_ms" | "partitions" | "max_messages" | "partition" | "limit" => json!(
                options
                    .next()
                    .ok_or_else(usage)?
                    .parse::<u32>()
                    .map_err(|_| usage())?
            ),
            "memory_mib" | "offset" | "from_offset" | "lease_generation" => json!(
                options
                    .next()
                    .ok_or_else(usage)?
                    .parse::<u64>()
                    .map_err(|_| usage())?
            ),
            _ => Value::String(options.next().ok_or_else(usage)?.clone()),
        };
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
