//! Local stdio adapter. No shell dispatch and no caller-selected pane identity.
use poimen_protocol::{
    FrameError, RequestBody, ResponseBody,
    coordination::{COORDINATION, Coordination, EVIDENCE},
};
use poimen_sdk::{PoimenClient, SdkError};
use rmcp::{
    ErrorData, RoleServer, ServerHandler, ServiceExt,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ListToolsResult,
        PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
    },
    service::RequestContext,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

const CALL_TIMEOUT: Duration = Duration::from_secs(10);

fn map_sdk_error(error: SdkError) -> Value {
    match error {
        SdkError::Frame(FrameError::TooLarge(_)) => json!({
            "code": "frame_too_large",
            "message": "coordination payload exceeds frame limit",
        }),
        SdkError::Daemon { code, message } => json!({
            "code": code,
            "message": message,
        }),
        other if other.is_timeout() => json!({
            "code": "daemon_timeout",
            "message": other.to_string(),
        }),
        other => json!({
            "code": "daemon_unavailable",
            "message": other.to_string(),
        }),
    }
}

pub fn call(socket: &Path, action: Coordination) -> Result<Value, Value> {
    let deadline = Instant::now() + CALL_TIMEOUT;
    let mut client = PoimenClient::connect_until(socket, deadline).map_err(map_sdk_error)?;
    if !client.supports(COORDINATION) || (action.requires_evidence() && !client.supports(EVIDENCE))
    {
        return Err(
            json!({"code":"unsupported_version","message":"daemon does not support required coordination capability"}),
        );
    }
    match client
        .call_until(RequestBody::Coordinate { action }, deadline)
        .map_err(map_sdk_error)?
    {
        ResponseBody::Coordination { data } => Ok(data),
        ResponseBody::Error { code, message } => Err(json!({"code":code,"message":message})),
        _ => Err(json!({"code":"unexpected_response","message":"unexpected daemon response"})),
    }
}

pub fn schema() -> Value {
    json!({"capability":COORDINATION,"evidence_capability":EVIDENCE,"tools":tools()})
}

// One tagged enum is the wire contract and the source of each tool's schema.
fn tools() -> Vec<Tool> {
    let schema = serde_json::to_value(schemars::schema_for!(Coordination)).unwrap();
    schema["oneOf"]
        .as_array()
        .expect("tagged actions")
        .iter()
        .map(|variant| {
            let mut input = variant.as_object().unwrap().clone();
            let name = input["properties"]["op"]["const"]
                .as_str()
                .unwrap()
                .to_owned();
            let description = input.remove("description").unwrap();
            input
                .get_mut("properties")
                .unwrap()
                .as_object_mut()
                .unwrap()
                .remove("op");
            input
                .get_mut("required")
                .unwrap()
                .as_array_mut()
                .unwrap()
                .retain(|v| v != "op");
            Tool::new(
                format!("poimen_{name}"),
                description.as_str().unwrap().to_owned(),
                input,
            )
        })
        .collect()
}

#[derive(Clone)]
struct Bridge {
    socket: PathBuf,
    slots: Arc<Semaphore>,
}
impl ServerHandler for Bridge {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }

    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(tools()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let invalid = || ErrorData::invalid_params("invalid coordination tool or arguments", None);
        let op = request.name.strip_prefix("poimen_").ok_or_else(invalid)?;
        let mut args = request.arguments.unwrap_or_default();
        if args.insert("op".into(), Value::String(op.into())).is_some() {
            return Err(invalid());
        }
        let action: Coordination =
            serde_json::from_value(Value::Object(args)).map_err(|_| invalid())?;
        let socket = self.socket.clone();
        let permit = self
            .slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| ErrorData::internal_error("busy", None))?;
        let result = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            call(&socket, action)
        })
        .await
        .map_err(|_| ErrorData::internal_error("coordination failed", None))?;
        Ok(match result {
            Ok(data) => CallToolResult::structured(data),
            Err(error) => CallToolResult::structured_error(error),
        }
        .into())
    }
}

pub fn serve(socket: PathBuf) -> Result<(), String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?
        .block_on(async {
            let server = Bridge {
                socket,
                slots: Arc::new(Semaphore::new(8)),
            };
            server
                .serve(rmcp::transport::stdio())
                .await
                .map_err(|e| e.to_string())?
                .waiting()
                .await
                .map_err(|e| e.to_string())?;
            Ok(())
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tools_have_a_closed_input_schema_and_no_identity_selector() {
        let tools = tools();
        assert_eq!(tools.len(), 32);
        for tool in tools {
            assert_eq!(tool.input_schema["additionalProperties"], false);
            for field in ["op", "workspace", "from", "pane", "program", "can_spawn"] {
                assert!(tool.input_schema["properties"].get(field).is_none());
            }
        }
    }

    #[test]
    fn sdk_errors_preserve_frame_daemon_and_timeout_categories() {
        let too_large = map_sdk_error(SdkError::Frame(FrameError::TooLarge(999_999)));
        assert_eq!(too_large["code"], "frame_too_large");

        let daemon = map_sdk_error(SdkError::Daemon {
            code: poimen_protocol::ErrorCode::PermissionDenied,
            message: "denied by scope".into(),
        });
        assert_eq!(daemon["code"], "permission_denied");
        assert_eq!(daemon["message"], "denied by scope");

        let timed_out = map_sdk_error(SdkError::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "deadline expired",
        )));
        assert_eq!(timed_out["code"], "daemon_timeout");
    }
}

#[test]
fn published_tool_contract_is_current() {
    let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/protocol/coordination-tools.json");
    let current = schema();
    if std::env::var("POIMEN_UPDATE_SCHEMA").as_deref() == Ok("1") {
        let bytes = serde_json::to_string_pretty(&current).unwrap() + "\n";
        std::fs::write(&path, bytes).unwrap();
    }
    let contract: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(current, contract);
}
