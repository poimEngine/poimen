//! Read the selected backend's model catalog without sending a prompt.
use crate::local_rpc::LocalRpc;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;
use std::time::Instant;

const UNAVAILABLE: &str = "catalog_unavailable";

fn add(models: &mut BTreeSet<String>, id: &Value) -> Result<(), &'static str> {
    let Some(id) = id.as_str() else {
        return Ok(());
    };
    if id.len() <= 128
        && id.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && !id.contains("..")
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.:/".contains(&b))
    {
        models.insert(id.into());
    }
    if models.len() > 256 {
        return Err("catalog_too_large");
    }
    Ok(())
}

fn request(
    rpc: &mut LocalRpc,
    id: u64,
    method: &str,
    params: Value,
    deadline: Instant,
) -> Result<Value, &'static str> {
    rpc.send(json!({"id":id,"method":method,"params":params}))
        .map_err(|_| UNAVAILABLE)?;
    rpc.response(id, deadline, |_| {})
}

pub fn codex(
    program: &str,
    profile: Option<&Path>,
    subscription: bool,
    deadline: Instant,
) -> Result<Vec<String>, &'static str> {
    let mut cmd = Command::new(program);
    cmd.arg("app-server")
        .env_remove("CODEX_HOME")
        .current_dir(std::env::temp_dir());
    if subscription {
        cmd.env_remove("OPENAI_API_KEY").env_remove("CODEX_API_KEY");
    }
    if let Some(profile) = profile {
        cmd.env("CODEX_HOME", profile);
    }
    let mut rpc = LocalRpc::start(&mut cmd).map_err(|_| UNAVAILABLE)?;
    request(
        &mut rpc,
        1,
        "initialize",
        json!({"clientInfo":{"name":"poimen","version":env!("CARGO_PKG_VERSION")},"capabilities":{}}),
        deadline,
    )?;
    rpc.send(json!({"method":"initialized"}))
        .map_err(|_| UNAVAILABLE)?;
    let auth = request(
        &mut rpc,
        2,
        "account/read",
        json!({"refreshToken":false}),
        deadline,
    )?;
    let kind = if subscription { "chatgpt" } else { "apiKey" };
    if auth["result"]["account"]["type"] != kind {
        return Err("account_login_required");
    }
    let mut models = BTreeSet::new();
    let mut cursor = Value::Null;
    let mut seen = BTreeSet::new();
    for id in 3..35 {
        let m = request(
            &mut rpc,
            id,
            "model/list",
            json!({"cursor":cursor,"limit":50,"includeHidden":false}),
            deadline,
        )?;
        let result = &m["result"];
        for m in result["data"].as_array().ok_or(UNAVAILABLE)? {
            if m["hidden"] != true {
                add(&mut models, &m["model"])?;
            }
        }
        match result["nextCursor"].as_str() {
            None => return Ok(models.into_iter().collect()),
            Some(s) if !s.is_empty() && s.len() <= 1024 && seen.insert(s.to_owned()) => {
                cursor = json!(s)
            }
            _ => return Err(UNAVAILABLE),
        }
    }
    Err("catalog_too_large")
}

pub fn claude(
    program: &str,
    args: &[String],
    profile: &Path,
    cloud: bool,
    deadline: Instant,
) -> Result<Vec<String>, &'static str> {
    let cwd = std::env::temp_dir();
    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(&cwd)
        .env("CLAUDE_CONFIG_DIR", profile);
    let mut rpc = LocalRpc::start(&mut cmd).map_err(|_| UNAVAILABLE)?;
    let call =
        |id, method, params| json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
    rpc.send(call(1,"initialize",json!({"protocolVersion":1,"clientCapabilities":{},"clientInfo":{"name":"poimen","version":env!("CARGO_PKG_VERSION")}}))).map_err(|_| UNAVAILABLE)?;
    let m = rpc.response(1, deadline, |_| {})?;
    if m["result"]["protocolVersion"] != 1
        || !m["result"]["agentCapabilities"]["auth"]["status"].is_object()
    {
        return Err(UNAVAILABLE);
    }
    rpc.send(call(2, "auth/status", json!({})))
        .map_err(|_| UNAVAILABLE)?;
    let m = rpc.response(2, deadline, |_| {})?;
    if !claude_api_authenticated(&m["result"], cloud) {
        return Err("claude_api_auth_required");
    }
    rpc.send(call(3, "session/new", json!({"cwd":cwd,"mcpServers":[]})))
        .map_err(|_| UNAVAILABLE)?;
    let mut authenticated = true;
    let m = rpc.response(3, deadline, |m| {
        if m["method"] == "auth/status_update" {
            authenticated = claude_api_authenticated(&m["params"], cloud);
        }
    })?;
    if !authenticated {
        return Err("claude_api_auth_required");
    }
    let mut models = BTreeSet::new();
    let result = &m["result"];
    let mut reported = false;
    if let Some(items) = result["models"]["availableModels"].as_array() {
        reported = true;
        for item in items {
            add(&mut models, &item["modelId"])?;
        }
    }
    for option in result["configOptions"].as_array().into_iter().flatten() {
        if option["category"] != "model" && option["id"] != "model" {
            continue;
        }
        if let Some(items) = option["options"].as_array() {
            reported = true;
            for item in items {
                add(&mut models, &item["value"])?;
                for sub in item["options"].as_array().into_iter().flatten() {
                    add(&mut models, &sub["value"])?;
                }
            }
        }
    }
    if !reported {
        return Err(UNAVAILABLE);
    }
    Ok(models.into_iter().collect())
}

pub(crate) fn claude_api_authenticated(status: &Value, cloud: bool) -> bool {
    status["state"] == "authenticated"
        && status["accounts"].as_array().is_some_and(|accounts| {
            let mut active = accounts.iter().filter(|a| a["active"] == true);
            active.next().is_some_and(|a| {
                let kind = a["_meta"]["claudeCode"]["kind"].as_str();
                if cloud {
                    kind == Some("external")
                        && matches!(
                            a["label"].as_str(),
                            Some("AWS Bedrock" | "Google Vertex AI" | "Azure AI Foundry")
                        )
                } else {
                    kind == Some("api_key")
                }
            }) && active.next().is_none()
        })
}
