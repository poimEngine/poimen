//! Scriptable JSON CLI commands for `workspace`, `tab`, `pane`, and `agent` (#73, #74, #107).
//!
//! Exit code contract:
//! - `0`: success (JSON printed to stdout)
//! - `1`: runtime error (JSON error printed to stderr)
//! - `2`: usage error (invalid flags, unknown key name, missing required arguments)

use crate::client::DaemonClient;
use poimen_daemon::{read_meta, session_dir};
use poimen_domain::session::SessionId;
use poimen_domain::topology::{PaneId, TabId, WorkspaceId};
use poimen_local::write_request;
use poimen_protocol::holder::{
    HolderRequest, HolderRequestBody, HolderResponse, HolderResponseBody, HolderStatus,
    ScreenSnapshot,
};
use poimen_protocol::{
    AgentInfo, ErrorCode, MessageKindInfo, RequestBody, ResponseBody, SessionInfo, StateInfo,
    read_frame,
};
use regex_automata::meta::Regex;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug)]
pub enum CliError {
    Message(String),
    JsonRuntime { code: String, message: String },
    Usage { json: bool, message: String },
}

fn usage(msg: impl Into<String>) -> CliError {
    CliError::Usage {
        json: true,
        message: msg.into(),
    }
}

pub(crate) fn runtime_err(code: impl Into<String>, msg: impl Into<String>) -> CliError {
    CliError::JsonRuntime {
        code: code.into(),
        message: msg.into(),
    }
}

pub(crate) fn daemon_err(code: ErrorCode, message: &str) -> CliError {
    let code_str = serde_json::to_value(code)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| format!("{code:?}").to_ascii_lowercase());
    runtime_err(code_str, message)
}

fn print_json(val: &Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(val).unwrap_or_else(|_| val.to_string())
    );
}

pub(crate) fn connect_daemon(runtime_dir: &Path) -> Result<DaemonClient, CliError> {
    DaemonClient::connect(runtime_dir).map_err(|e| runtime_err("daemon_unavailable", e))
}

pub(crate) fn list_sessions(client: &mut DaemonClient) -> Result<Vec<SessionInfo>, CliError> {
    match client
        .call(RequestBody::List)
        .map_err(|e| runtime_err("daemon_error", e))?
    {
        ResponseBody::Sessions { sessions } => Ok(sessions),
        ResponseBody::Error { code, message } => Err(daemon_err(code, &message)),
        other => Err(runtime_err(
            "unexpected_response",
            format!("unexpected list reply: {other:?}"),
        )),
    }
}

pub(crate) fn list_agents(
    client: &mut DaemonClient,
    workspace: Option<WorkspaceId>,
) -> Result<Vec<AgentInfo>, CliError> {
    match client
        .call(RequestBody::ListAgents { workspace })
        .map_err(|e| runtime_err("daemon_error", e))?
    {
        ResponseBody::Agents { agents } => Ok(agents),
        ResponseBody::Error { code, message } => Err(daemon_err(code, &message)),
        other => Err(runtime_err(
            "unexpected_response",
            format!("unexpected list_agents reply: {other:?}"),
        )),
    }
}

fn current_pane_from_env() -> Result<PaneId, CliError> {
    let raw = std::env::var("POIMEN_PANE_ID").map_err(|_| {
        runtime_err(
            "missing_caller_context",
            "--current requires POIMEN_PANE_ID in the environment",
        )
    })?;
    raw.parse::<PaneId>()
        .map_err(|e| runtime_err("invalid_caller_context", e.to_string()))
}

fn current_workspace_from_env() -> Result<WorkspaceId, CliError> {
    let raw = std::env::var("POIMEN_WORKSPACE_ID").map_err(|_| {
        runtime_err(
            "missing_caller_context",
            "POIMEN_WORKSPACE_ID is not set in the environment",
        )
    })?;
    raw.parse::<WorkspaceId>()
        .map_err(|e| runtime_err("invalid_caller_context", e.to_string()))
}

fn current_tab_from_env() -> Option<TabId> {
    std::env::var("POIMEN_TAB_ID")
        .ok()
        .and_then(|s| s.parse().ok())
}

fn resolve_pane_session(client: &mut DaemonClient, pane: PaneId) -> Result<SessionInfo, CliError> {
    client.0.resolve_pane(pane).map_err(|err| match err {
        poimen_sdk::SdkError::Daemon {
            code: ErrorCode::UnknownSession,
            message,
        } => runtime_err("unknown_pane", message),
        poimen_sdk::SdkError::Daemon { code, message } => daemon_err(code, &message),
        other => runtime_err("daemon_error", other.to_string()),
    })
}

fn resolve_agent_or_pane(
    client: &mut DaemonClient,
    target: &str,
) -> Result<(SessionInfo, PaneId, Option<String>), CliError> {
    let clean = target.strip_prefix('@').unwrap_or(target);
    if let Ok(pane) = clean.parse::<PaneId>() {
        let info = resolve_pane_session(client, pane)?;
        return Ok((info, pane, None));
    }
    let ws_filter = std::env::var("POIMEN_WORKSPACE_ID")
        .ok()
        .and_then(|s| s.parse::<WorkspaceId>().ok());
    let mut agents = list_agents(client, ws_filter)?;
    if !agents.iter().any(|a| a.name == clean) && ws_filter.is_some() {
        agents = list_agents(client, None)?;
    }
    let found = agents
        .into_iter()
        .find(|a| a.name == clean)
        .ok_or_else(|| runtime_err("unknown_agent", format!("unknown agent or pane {target:?}")))?;
    let info = resolve_pane_session(client, found.pane)?;
    Ok((info, found.pane, Some(found.name)))
}

fn resolve_pane_ref(client: &mut DaemonClient, raw: &str) -> Result<PaneId, CliError> {
    let clean = raw.strip_prefix('@').unwrap_or(raw);
    if let Ok(pane) = clean.parse::<PaneId>() {
        return Ok(pane);
    }
    let ws_filter = std::env::var("POIMEN_WORKSPACE_ID")
        .ok()
        .and_then(|s| s.parse::<WorkspaceId>().ok());
    let mut agents = list_agents(client, ws_filter)?;
    if !agents.iter().any(|a| a.name == clean) && ws_filter.is_some() {
        agents = list_agents(client, None)?;
    }
    agents
        .into_iter()
        .find(|a| a.name == clean)
        .map(|a| a.pane)
        .ok_or_else(|| runtime_err("unknown_agent", format!("unknown agent or pane {raw:?}")))
}

fn connect_holder(runtime_dir: &Path, session: SessionId) -> Result<UnixStream, CliError> {
    let sock = session_dir(runtime_dir, session).join("holder.sock");
    let mut stream = UnixStream::connect(&sock).map_err(|e| {
        runtime_err(
            "holder_unavailable",
            format!(
                "cannot connect to holder {session} at {}: {e}",
                sock.display()
            ),
        )
    })?;
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|e| runtime_err("io_error", e.to_string()))?;
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .map_err(|e| runtime_err("io_error", e.to_string()))?;
    write_request(
        &mut stream,
        &HolderRequest {
            id: 1,
            body: HolderRequestBody::Hello {
                versions: vec![1],
                session,
            },
        },
    )
    .map_err(|e| runtime_err("holder_error", format!("{e:?}")))?;
    let res: HolderResponse =
        read_frame(&mut stream).map_err(|e| runtime_err("holder_error", format!("{e:?}")))?;
    match res.body {
        HolderResponseBody::HelloOk { version: 1, .. } => Ok(stream),
        HolderResponseBody::Error { code, message } => Err(daemon_err(code, &message)),
        other => Err(runtime_err(
            "holder_error",
            format!("unexpected hello reply: {other:?}"),
        )),
    }
}

fn holder_call(
    stream: &mut UnixStream,
    id: u64,
    body: HolderRequestBody,
) -> Result<HolderResponseBody, CliError> {
    write_request(stream, &HolderRequest { id, body })
        .map_err(|e| runtime_err("holder_error", format!("{e:?}")))?;
    let res: HolderResponse =
        read_frame(stream).map_err(|e| runtime_err("holder_error", format!("{e:?}")))?;
    Ok(res.body)
}

fn holder_status(runtime_dir: &Path, session: SessionId) -> Result<HolderStatus, CliError> {
    let mut stream = connect_holder(runtime_dir, session)?;
    match holder_call(&mut stream, 2, HolderRequestBody::Status)? {
        HolderResponseBody::Status { status } => Ok(status),
        HolderResponseBody::Error { code, message } => Err(daemon_err(code, &message)),
        other => Err(runtime_err(
            "holder_error",
            format!("unexpected status reply: {other:?}"),
        )),
    }
}

fn holder_screen(runtime_dir: &Path, session: SessionId) -> Result<ScreenSnapshot, CliError> {
    let mut stream = connect_holder(runtime_dir, session)?;
    match holder_call(&mut stream, 2, HolderRequestBody::Screen)? {
        HolderResponseBody::Screen { screen } => Ok(screen),
        HolderResponseBody::Error { code, message } => Err(daemon_err(code, &message)),
        other => Err(runtime_err(
            "holder_error",
            format!("unexpected screen reply: {other:?}"),
        )),
    }
}

fn holder_snapshot(runtime_dir: &Path, session: SessionId) -> Result<(u64, Vec<u8>), CliError> {
    let mut stream = connect_holder(runtime_dir, session)?;
    match holder_call(&mut stream, 2, HolderRequestBody::Snapshot)? {
        HolderResponseBody::Snapshot { offset, data } => Ok((offset, data)),
        HolderResponseBody::Error { code, message } => Err(daemon_err(code, &message)),
        other => Err(runtime_err(
            "holder_error",
            format!("unexpected snapshot reply: {other:?}"),
        )),
    }
}

pub(crate) fn holder_write(
    runtime_dir: &Path,
    session: SessionId,
    data: Vec<u8>,
) -> Result<u64, CliError> {
    let mut stream = connect_holder(runtime_dir, session)?;
    let status = match holder_call(&mut stream, 2, HolderRequestBody::Status)? {
        HolderResponseBody::Status { status } => status,
        HolderResponseBody::Error { code, message } => return Err(daemon_err(code, &message)),
        other => {
            return Err(runtime_err(
                "holder_error",
                format!("unexpected status reply: {other:?}"),
            ));
        }
    };
    let next_seq = status.last_input_seq + 1;
    match holder_call(
        &mut stream,
        3,
        HolderRequestBody::Write {
            input_seq: next_seq,
            data,
            grant_id: None,
        },
    )? {
        HolderResponseBody::Done | HolderResponseBody::Duplicate => Ok(status.output_offset),
        HolderResponseBody::Error { code, message } => Err(daemon_err(code, &message)),
        other => Err(runtime_err(
            "holder_error",
            format!("unexpected write reply: {other:?}"),
        )),
    }
}

fn screen_lines(screen: &ScreenSnapshot) -> Vec<String> {
    screen
        .lines
        .iter()
        .map(|row| {
            row.runs
                .iter()
                .map(|r| r.text.as_str())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect()
}

fn read_pane_text(
    runtime_dir: &Path,
    session: SessionId,
    mode: &str,
    max_lines: Option<usize>,
) -> Result<(Vec<String>, String, u64), CliError> {
    match mode {
        "visible" => {
            let screen = holder_screen(runtime_dir, session)?;
            let mut lines = screen_lines(&screen);
            if let Some(n) = max_lines
                && lines.len() > n
            {
                let start = lines.len() - n;
                lines = lines.split_off(start);
            }
            let text = lines.join("\n");
            Ok((lines, text, screen.output_offset))
        }
        "unwrapped" => {
            let screen = holder_screen(runtime_dir, session)?;
            let raw = screen_lines(&screen);
            let mut unwrapped = Vec::new();
            for line in raw {
                if !line.is_empty() {
                    unwrapped.push(line);
                }
            }
            if let Some(n) = max_lines
                && unwrapped.len() > n
            {
                let start = unwrapped.len() - n;
                unwrapped = unwrapped.split_off(start);
            }
            let text = unwrapped.join("\n");
            Ok((unwrapped, text, screen.output_offset))
        }
        "recent" => {
            let (offset, data) = holder_snapshot(runtime_dir, session)?;
            let text_raw = String::from_utf8_lossy(&data).into_owned();
            let mut lines: Vec<String> = text_raw
                .lines()
                .map(|l| l.trim_end_matches('\r').to_string())
                .collect();
            if let Some(n) = max_lines
                && lines.len() > n
            {
                let start = lines.len() - n;
                lines = lines.split_off(start);
            }
            let text = lines.join("\n");
            Ok((lines, text, offset + data.len() as u64))
        }
        other => Err(usage(format!(
            "invalid --mode {other:?} (expected visible, recent, or unwrapped)"
        ))),
    }
}

/// Detect whether the screen currently displays an approval/confirmation prompt so `agent prompt`
/// can reject with `agent_blocked` instead of injecting text into a confirmation dialog.
pub fn looks_blocked_for_approval(screen_text: &str) -> bool {
    let lower = screen_text.to_ascii_lowercase();
    [
        "do you want to proceed",
        "approve this",
        "allow this",
        "waiting for approval",
        "[y/n]",
        "(y/n)",
        "press y to approve",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Validate and encode every key name in `keys` BEFORE writing a single byte to the PTY.
pub fn encode_key_names(keys: &[String]) -> Result<Vec<u8>, CliError> {
    if keys.is_empty() {
        return Err(usage("pane send-keys requires at least one key name"));
    }
    let mut out = Vec::new();
    for raw in keys {
        if let Some(lit) = raw.strip_prefix("literal:") {
            out.extend_from_slice(lit.as_bytes());
            continue;
        }
        match raw.as_str() {
            "Enter" | "enter" | "CR" => out.push(b'\r'),
            "Tab" | "tab" => out.push(b'\t'),
            "Esc" | "esc" | "Escape" => out.push(0x1b),
            "Space" | "space" => out.push(b' '),
            "BSpace" | "Backspace" => out.push(0x7f),
            "Up" => out.extend_from_slice(b"\x1b[A"),
            "Down" => out.extend_from_slice(b"\x1b[B"),
            "Right" => out.extend_from_slice(b"\x1b[C"),
            "Left" => out.extend_from_slice(b"\x1b[D"),
            "Home" => out.extend_from_slice(b"\x1b[H"),
            "End" => out.extend_from_slice(b"\x1b[F"),
            "PgUp" | "PageUp" => out.extend_from_slice(b"\x1b[5~"),
            "PgDn" | "PageDown" => out.extend_from_slice(b"\x1b[6~"),
            _ if raw.starts_with("C-") || raw.starts_with("c-") => {
                let ch = raw[2..].chars().next();
                if raw.len() != 3 {
                    return Err(usage(format!("unknown key name {raw:?}")));
                }
                let byte = match ch {
                    Some(c) if c.is_ascii_alphabetic() => (c.to_ascii_lowercase() as u8) - b'a' + 1,
                    Some('@') => 0x00,
                    Some('[') => 0x1b,
                    Some('\\') => 0x1c,
                    Some(']') => 0x1d,
                    _ => return Err(usage(format!("unknown key name {raw:?}"))),
                };
                out.push(byte);
            }
            _ if raw.starts_with("M-") || raw.starts_with("m-") => {
                if raw.len() != 3 {
                    return Err(usage(format!("unknown key name {raw:?}")));
                }
                let ch = raw.as_bytes()[2];
                if !ch.is_ascii_graphic() {
                    return Err(usage(format!("unknown key name {raw:?}")));
                }
                out.push(0x1b);
                out.push(ch);
            }
            single if single.chars().count() == 1 => {
                out.extend_from_slice(single.as_bytes());
            }
            other => {
                return Err(usage(format!(
                    "unknown key name {other:?}; use Enter, Tab, Esc, Space, BSpace, Up/Down/Left/Right, C-<key>, M-<key>, single char, or literal:<text>"
                )));
            }
        }
    }
    Ok(out)
}

fn state_label(state: &StateInfo) -> &'static str {
    match state {
        StateInfo::Starting => "starting",
        StateInfo::Running => "running",
        StateInfo::Stopping => "stopping",
        StateInfo::Exited { .. } => "exited",
        StateInfo::Terminated { .. } => "terminated",
        StateInfo::Failed => "failed",
    }
}

/// Display names set with `rename`; an old daemon without the request yields none.
fn fetch_labels(client: &mut DaemonClient) -> BTreeMap<String, String> {
    match client.call(RequestBody::ListLabels) {
        Ok(ResponseBody::Labels { labels }) => labels,
        _ => BTreeMap::new(),
    }
}

/// `poimen <workspace|tab|pane> rename <id> <name...>`; an empty name clears it.
fn run_rename(runtime_dir: &Path, kind: &str, args: &[String]) -> Result<(), CliError> {
    let Some(target) = args.first() else {
        return Err(usage(format!("usage: poimen {kind} rename <id> <name>")));
    };
    let ok = match kind {
        "workspace" => target.parse::<WorkspaceId>().is_ok(),
        "tab" => target.parse::<TabId>().is_ok(),
        _ => target.parse::<PaneId>().is_ok(),
    };
    if !ok {
        return Err(usage(format!("{target:?} is not a valid {kind} id")));
    }
    let name = args[1..].join(" ");
    let mut client = connect_daemon(runtime_dir)?;
    match client
        .call(RequestBody::SetLabel {
            target: target.clone(),
            label: Some(name).filter(|n| !n.trim().is_empty()),
        })
        .map_err(|e| runtime_err("daemon_error", e))?
    {
        ResponseBody::LabelSet { target, label } => {
            print_json(&json!({ "ok": true, "id": target, "name": label }));
            Ok(())
        }
        ResponseBody::Error { code, message } => Err(daemon_err(code, &message)),
        other => Err(runtime_err(
            "unexpected_response",
            format!("unexpected rename reply: {other:?}"),
        )),
    }
}

fn topology_entries(
    client: &mut DaemonClient,
) -> Result<Vec<poimen_protocol::TopologyEntry>, CliError> {
    match client
        .call(RequestBody::ListTopology { cursor: None })
        .map_err(|e| runtime_err("daemon_error", e))?
    {
        ResponseBody::Topology { entries, .. } => Ok(entries),
        ResponseBody::Error { code, message } => Err(daemon_err(code, &message)),
        other => Err(runtime_err(
            "unexpected_response",
            format!("unexpected topology reply: {other:?}"),
        )),
    }
}

fn live(s: &SessionInfo) -> bool {
    matches!(
        s.state,
        StateInfo::Starting | StateInfo::Running | StateInfo::Stopping
    )
}

pub fn run_workspace(runtime_dir: &Path, args: &[String]) -> Result<(), CliError> {
    let sub = args.first().map(String::as_str).unwrap_or("");
    match sub {
        "list" => {
            let mut client = connect_daemon(runtime_dir)?;
            let sessions = list_sessions(&mut client)?;
            let labels = fetch_labels(&mut client);
            let mut workspaces: BTreeMap<WorkspaceId, (BTreeSet<TabId>, usize)> = BTreeMap::new();
            for node in topology_entries(&mut client)? {
                let entry = workspaces.entry(node.workspace).or_default();
                if let Some(tab) = node.tab {
                    entry.0.insert(tab);
                }
            }
            for s in sessions.iter().filter(|s| live(s)) {
                if let Some(t) = &s.topology {
                    let entry = workspaces.entry(t.workspace).or_default();
                    entry.0.insert(t.tab);
                    entry.1 += 1;
                }
            }
            let list: Vec<Value> = workspaces
                .into_iter()
                .map(|(workspace, (tabs, panes))| {
                    let id = workspace.to_string();
                    json!({"id":id,"name":labels.get(&id),
                      "tabs":tabs.iter().map(ToString::to_string).collect::<Vec<_>>(),
                      "pane_count":panes})
                })
                .collect();
            print_json(&json!({ "ok": true, "workspaces": list }));
            Ok(())
        }
        "new" => {
            let mut client = connect_daemon(runtime_dir)?;
            match client
                .call(RequestBody::CreateWorkspace)
                .map_err(|e| runtime_err("daemon_error", e))?
            {
                ResponseBody::WorkspaceCreated { workspace } => {
                    print_json(&json!({ "ok": true, "workspace": workspace.to_string() }));
                    Ok(())
                }
                ResponseBody::Error { code, message } => Err(daemon_err(code, &message)),
                other => Err(runtime_err(
                    "unexpected_response",
                    format!("unexpected create_workspace reply: {other:?}"),
                )),
            }
        }
        "rename" => run_rename(runtime_dir, "workspace", &args[1..]),
        _ => Err(usage("usage: poimen workspace <list|new|rename>")),
    }
}

pub fn run_tab(runtime_dir: &Path, args: &[String]) -> Result<(), CliError> {
    let sub = args.first().map(String::as_str).unwrap_or("");
    if sub == "rename" {
        return run_rename(runtime_dir, "tab", &args[1..]);
    }
    if !matches!(sub, "list" | "new") {
        return Err(usage(
            "usage: poimen tab <list|new|rename> [--workspace <W>]",
        ));
    }
    let mut ws_filter: Option<WorkspaceId> = None;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--workspace" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--workspace requires a workspace id"))?;
                ws_filter = Some(
                    v.parse()
                        .map_err(|e| usage(format!("invalid --workspace: {e}")))?,
                );
                i += 2;
            }
            other => return Err(usage(format!("unknown option {other:?}"))),
        }
    }
    let mut client = connect_daemon(runtime_dir)?;
    if sub == "new" {
        let ws = match ws_filter {
            Some(w) => w,
            None => current_workspace_from_env()?,
        };
        return match client
            .call(RequestBody::CreateTab { workspace: ws })
            .map_err(|e| runtime_err("daemon_error", e))?
        {
            ResponseBody::TabCreated { tab } => {
                print_json(&json!({
                    "ok": true,
                    "workspace": ws.to_string(),
                    "tab": tab.to_string(),
                }));
                Ok(())
            }
            ResponseBody::Error { code, message } => Err(daemon_err(code, &message)),
            other => Err(runtime_err(
                "unexpected_response",
                format!("unexpected create_tab reply: {other:?}"),
            )),
        };
    }
    let sessions = list_sessions(&mut client)?;
    let labels = fetch_labels(&mut client);
    let mut tabs: BTreeMap<TabId, Vec<String>> = BTreeMap::new();
    for node in topology_entries(&mut client)? {
        if let Some(tab) = node.tab
            && ws_filter.is_none_or(|w| w == node.workspace)
        {
            tabs.entry(tab).or_default();
        }
    }
    for s in sessions.iter().filter(|s| live(s)) {
        if let Some(t) = &s.topology
            && ws_filter.is_none_or(|w| w == t.workspace)
        {
            tabs.entry(t.tab).or_default().push(t.pane.to_string());
        }
    }
    let list: Vec<Value> = tabs.into_iter().map(|(tab,panes)| {
        let id = tab.to_string();
        json!({"id":id,"name":labels.get(&id),"workspace":tab.workspace().to_string(),"panes":panes})
    }).collect();
    print_json(&json!({ "ok": true, "tabs": list }));
    Ok(())
}

pub fn run_pane(runtime_dir: &Path, args: &[String]) -> Result<(), CliError> {
    let Some(sub) = args.first().map(String::as_str) else {
        return Err(usage(
            "usage: poimen pane <list|resolve|split|run|read|wait-output|send-keys> ...",
        ));
    };
    let rest = &args[1..];
    match sub {
        "list" => run_pane_list(runtime_dir, rest),
        "resolve" => {
            let (pane, extra) = parse_pane_target(rest)?;
            if !extra.is_empty() {
                return Err(usage("usage: poimen pane resolve <pane-id>|--current"));
            }
            let mut client = connect_daemon(runtime_dir)?;
            let info = resolve_pane_session(&mut client, pane)?;
            print_json(
                &json!({"ok":true,"pane":pane.to_string(),"session":info.id.to_string(),"topology":info.topology,"state":info.state}),
            );
            Ok(())
        }
        "rename" => run_rename(runtime_dir, "pane", rest),
        "split" => run_pane_split(runtime_dir, rest),
        "run" => run_pane_run(runtime_dir, rest),
        "read" => run_pane_read(runtime_dir, rest),
        "wait-output" => run_pane_wait_output(runtime_dir, rest),
        "send-keys" => run_pane_send_keys(runtime_dir, rest),
        other => Err(usage(format!("unknown pane subcommand {other:?}"))),
    }
}

fn run_pane_list(runtime_dir: &Path, args: &[String]) -> Result<(), CliError> {
    let mut ws_filter: Option<WorkspaceId> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--workspace" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--workspace requires a workspace id"))?;
                ws_filter = Some(
                    v.parse()
                        .map_err(|e| usage(format!("invalid --workspace: {e}")))?,
                );
                i += 2;
            }
            other => return Err(usage(format!("unknown option {other:?}"))),
        }
    }
    let mut client = connect_daemon(runtime_dir)?;
    let sessions = list_sessions(&mut client)?;
    let labels = fetch_labels(&mut client);
    let panes: Vec<Value> = sessions
        .into_iter()
        .filter_map(|s| {
            let t = s.topology?;
            if let Some(filter) = ws_filter
                && t.workspace != filter
            {
                return None;
            }
            let child_pid = read_meta(&session_dir(runtime_dir, s.id))
                .ok()
                .map(|m| m.child_pid);
            Some(json!({
                "name": labels.get(&t.pane.to_string()),
                "pane": t.pane.to_string(),
                "session": s.id.to_string(),
                "workspace": t.workspace.to_string(),
                "tab": t.tab.to_string(),
                "machine": t.machine.to_string(),
                "state": state_label(&s.state),
                "child_pid": child_pid,
            }))
        })
        .collect();
    print_json(&json!({ "ok": true, "panes": panes }));
    Ok(())
}

fn run_pane_split(runtime_dir: &Path, args: &[String]) -> Result<(), CliError> {
    let mut use_current = false;
    let mut explicit_pane: Option<PaneId> = None;
    let mut no_focus = false;
    let mut cwd: Option<String> = None;
    let mut cmd_slice: &[String] = &[];
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--current" => {
                use_current = true;
                i += 1;
            }
            "--no-focus" => {
                no_focus = true;
                i += 1;
            }
            "--pane" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--pane requires a pane id"))?;
                explicit_pane = Some(
                    v.parse()
                        .map_err(|e| usage(format!("invalid --pane: {e}")))?,
                );
                i += 2;
            }
            "--cwd" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--cwd requires a path"))?;
                cwd = Some(v.clone());
                i += 2;
            }
            "--" => {
                cmd_slice = &args[i + 1..];
                break;
            }
            other => return Err(usage(format!("unknown pane split option {other:?}"))),
        }
    }

    let mut client = connect_daemon(runtime_dir)?;
    let (workspace, tab) = if let Some(p) = explicit_pane {
        let info = resolve_pane_session(&mut client, p)?;
        let topo = info
            .topology
            .ok_or_else(|| runtime_err("missing_topology", "target session lacks topology"))?;
        (Some(topo.workspace), Some(topo.tab))
    } else if use_current {
        let p = current_pane_from_env()?;
        let info = resolve_pane_session(&mut client, p)?;
        let topo = info
            .topology
            .ok_or_else(|| runtime_err("missing_topology", "current session lacks topology"))?;
        (Some(topo.workspace), Some(topo.tab))
    } else {
        (
            std::env::var("POIMEN_WORKSPACE_ID")
                .ok()
                .and_then(|s| s.parse().ok()),
            current_tab_from_env(),
        )
    };

    let (program, prog_args) = if let Some((first, rest)) = cmd_slice.split_first() {
        (first.clone(), rest.to_vec())
    } else {
        let shell = std::env::var("SHELL")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "sh".to_string());
        (shell, Vec::new())
    };

    match client
        .call(RequestBody::Create {
            program,
            args: prog_args,
            cwd,
            workspace,
            tab,
            request_id: None,
            extra_env: Default::default(),
        })
        .map_err(|e| runtime_err("daemon_error", e))?
    {
        ResponseBody::Created { info } => {
            let child_pid = read_meta(&session_dir(runtime_dir, info.id))
                .ok()
                .map(|m| m.child_pid);
            let topo = info
                .topology
                .ok_or_else(|| runtime_err("missing_topology", "created session lacks topology"))?;
            print_json(&json!({
                "ok": true,
                "pane": topo.pane.to_string(),
                "session": info.id.to_string(),
                "workspace": topo.workspace.to_string(),
                "tab": topo.tab.to_string(),
                "machine": topo.machine.to_string(),
                "child_pid": child_pid,
                "focus_moved": !no_focus,
            }));
            Ok(())
        }
        ResponseBody::Error { code, message } => Err(daemon_err(code, &message)),
        other => Err(runtime_err(
            "unexpected_response",
            format!("unexpected create reply: {other:?}"),
        )),
    }
}

fn parse_pane_target(args: &[String]) -> Result<(PaneId, &[String]), CliError> {
    let Some(first) = args.first() else {
        return Err(usage("missing target pane (pass <pane-id> or --current)"));
    };
    if first == "--current" {
        Ok((current_pane_from_env()?, &args[1..]))
    } else {
        let pane: PaneId = first
            .parse()
            .map_err(|e| usage(format!("invalid pane id {first:?}: {e}")))?;
        Ok((pane, &args[1..]))
    }
}

fn run_pane_run(runtime_dir: &Path, args: &[String]) -> Result<(), CliError> {
    let (pane, rest) = parse_pane_target(args)?;
    if rest.is_empty() {
        return Err(usage("usage: poimen pane run <--current | PANE> <COMMAND>"));
    }
    let command = rest.join(" ");
    let mut client = connect_daemon(runtime_dir)?;
    let info = resolve_pane_session(&mut client, pane)?;
    let mut payload = command.into_bytes();
    payload.push(b'\r');
    let len = payload.len();
    holder_write(runtime_dir, info.id, payload)?;
    print_json(&json!({
        "ok": true,
        "pane": pane.to_string(),
        "session": info.id.to_string(),
        "bytes_written": len,
    }));
    Ok(())
}

fn run_pane_read(runtime_dir: &Path, args: &[String]) -> Result<(), CliError> {
    let (pane, rest) = parse_pane_target(args)?;
    let mut mode = "visible".to_string();
    let mut max_lines: Option<usize> = None;
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--mode" => {
                let v = rest
                    .get(i + 1)
                    .ok_or_else(|| usage("--mode requires visible, recent, or unwrapped"))?;
                mode = v.clone();
                i += 2;
            }
            "--lines" => {
                let v = rest
                    .get(i + 1)
                    .ok_or_else(|| usage("--lines requires a number"))?;
                max_lines = Some(
                    v.parse()
                        .map_err(|_| usage(format!("invalid --lines {v:?}")))?,
                );
                i += 2;
            }
            other => return Err(usage(format!("unknown pane read option {other:?}"))),
        }
    }
    let mut client = connect_daemon(runtime_dir)?;
    let info = resolve_pane_session(&mut client, pane)?;
    let (lines, text, output_offset) = read_pane_text(runtime_dir, info.id, &mode, max_lines)?;
    print_json(&json!({
        "ok": true,
        "pane": pane.to_string(),
        "session": info.id.to_string(),
        "mode": mode,
        "lines": lines,
        "text": text,
        "output_offset": output_offset,
    }));
    Ok(())
}

fn run_pane_wait_output(runtime_dir: &Path, args: &[String]) -> Result<(), CliError> {
    let (pane, rest) = parse_pane_target(args)?;
    let mut needle: Option<String> = None;
    let mut regex_pat: Option<String> = None;
    let mut timeout_ms: u64 = 5_000;
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--match" => {
                let v = rest
                    .get(i + 1)
                    .ok_or_else(|| usage("--match requires a pattern"))?;
                needle = Some(v.clone());
                i += 2;
            }
            "--regex" => {
                let v = rest
                    .get(i + 1)
                    .ok_or_else(|| usage("--regex requires a pattern"))?;
                regex_pat = Some(v.clone());
                i += 2;
            }
            "--timeout-ms" => {
                let v = rest
                    .get(i + 1)
                    .ok_or_else(|| usage("--timeout-ms requires milliseconds"))?;
                timeout_ms = v
                    .parse()
                    .map_err(|_| usage(format!("invalid --timeout-ms {v:?}")))?;
                i += 2;
            }
            other => return Err(usage(format!("unknown wait-output option {other:?}"))),
        }
    }
    if needle.is_none() && regex_pat.is_none() {
        return Err(usage(
            "pane wait-output requires --match <TEXT> or --regex <PATTERN>",
        ));
    }
    let compiled_re = match regex_pat {
        Some(ref pat) => {
            Some(Regex::new(pat).map_err(|e| usage(format!("invalid --regex {pat:?}: {e}")))?)
        }
        None => None,
    };

    use poimen_sdk::{OutputMatch, OutputReader, PoimenClient, SdkError};
    // Zero asks for one snapshot. Bound the transport even for that case.
    let budget = if timeout_ms == 0 {
        Duration::from_secs(1)
    } else {
        Duration::from_millis(timeout_ms)
    };
    let deadline = Instant::now()
        .checked_add(budget)
        .ok_or_else(|| usage("timeout out of range"))?;
    let timeout = || {
        runtime_err(
            "timeout",
            format!("timed out after {timeout_ms}ms waiting for output on {pane}"),
        )
    };
    let map_error = |err: SdkError| match err {
        e if e.is_timeout() => timeout(),
        SdkError::Daemon {
            code: ErrorCode::UnknownSession,
            message,
        } => runtime_err("unknown_pane", message),
        SdkError::Daemon { code, message } => daemon_err(code, &message),
        other => runtime_err("connection_error", other.to_string()),
    };
    let mut client =
        PoimenClient::connect_until(&poimen_daemon::socket_path(runtime_dir), deadline)
            .map_err(map_error)?;
    let info = client
        .resolve_pane_until(pane, deadline)
        .map_err(map_error)?;
    let socket = session_dir(runtime_dir, info.id).join("holder.sock");
    let mut reader = OutputReader::connect_until(&socket, info.id, deadline).map_err(map_error)?;
    let outcome = reader
        .wait_until(deadline, timeout_ms == 0, |combined| {
            if let Some(sub) = &needle
                && combined.contains(sub)
            {
                return Some(sub.clone());
            }
            let m = compiled_re.as_ref()?.find(combined)?;
            Some(combined[m.start()..m.end()].to_owned())
        })
        .map_err(map_error)?;
    match outcome {
        OutputMatch::Matched {
            value,
            output_offset,
        } => {
            print_json(
                &json!({"ok":true,"pane":pane.to_string(),"session":info.id.to_string(),
                            "matched":true,"match":value,"output_offset":output_offset}),
            );
            Ok(())
        }
        OutputMatch::NotMatched => Err(timeout()),
        OutputMatch::Exited => Err(runtime_err(
            "session_exited",
            format!("session ended before the requested output on {pane}"),
        )),
    }
}

fn run_pane_send_keys(runtime_dir: &Path, args: &[String]) -> Result<(), CliError> {
    let (pane, rest) = parse_pane_target(args)?;
    // Validate ALL keys before connecting or sending anything to the PTY!
    let encoded = encode_key_names(rest)?;
    let len = encoded.len();
    let mut client = connect_daemon(runtime_dir)?;
    let info = resolve_pane_session(&mut client, pane)?;
    holder_write(runtime_dir, info.id, encoded)?;
    print_json(&json!({
        "ok": true,
        "pane": pane.to_string(),
        "session": info.id.to_string(),
        "bytes_written": len,
    }));
    Ok(())
}

pub fn run_agent(runtime_dir: &Path, args: &[String]) -> Result<(), CliError> {
    let Some(sub) = args.first().map(String::as_str) else {
        return Err(usage(
            "usage: poimen agent <coord|whoami|start|list|prompt|wait|read|send|inbox|ack|register-wait|resolve-wait|cancel-wait|waits> ...",
        ));
    };
    let rest = &args[1..];
    match sub {
        "whoami" => {
            print_json(&agent_identity(runtime_dir, rest)?);
            Ok(())
        }
        "simulate" => simulate(runtime_dir, rest),
        "coord" => crate::commands::coordinate(runtime_dir, rest),
        "start" => run_agent_start(runtime_dir, rest),
        "list" => run_agent_list(runtime_dir, rest),
        "prompt" => run_agent_prompt(runtime_dir, rest),
        "wait" => run_agent_wait(runtime_dir, rest),
        "read" => run_agent_read(runtime_dir, rest),
        "send" => run_agent_send(runtime_dir, rest),
        "inbox" => run_agent_inbox(runtime_dir, rest),
        "ack" => run_agent_ack(runtime_dir, rest),
        "register-wait" => run_agent_register_wait(runtime_dir, rest),
        "resolve-wait" => run_agent_update_wait(runtime_dir, rest, true),
        "cancel-wait" => run_agent_update_wait(runtime_dir, rest, false),
        "waits" => run_agent_waits(runtime_dir, rest),
        other => Err(usage(format!("unknown agent subcommand {other:?}"))),
    }
}

fn agent_identity(runtime_dir: &Path, args: &[String]) -> Result<Value, CliError> {
    let mut explicit_target: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--pane" | "--agent" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--pane requires a pane id or agent name"))?;
                explicit_target = Some(v.clone());
                i += 2;
            }
            "--current" => {
                explicit_target = None;
                i += 1;
            }
            other => return Err(usage(format!("unknown agent whoami option {other:?}"))),
        }
    }

    let mut client = connect_daemon(runtime_dir)?;
    let pane = match explicit_target {
        Some(ref raw) => resolve_pane_ref(&mut client, raw)?,
        None => current_pane_from_env()?,
    };
    let sessions = list_sessions(&mut client)?;
    let session_map: BTreeMap<SessionId, SessionInfo> =
        sessions.into_iter().map(|s| (s.id, s)).collect();
    let self_session = session_map
        .values()
        .find(|s| s.topology.as_ref().is_some_and(|t| t.pane == pane))
        .cloned();
    let workspace = self_session
        .as_ref()
        .and_then(|s| s.topology.as_ref().map(|t| t.workspace))
        .unwrap_or_else(|| pane.workspace());
    let agents = list_agents(&mut client, Some(workspace))?;
    let self_agent = agents.iter().find(|a| a.pane == pane).cloned();

    let peers: Vec<Value> = agents
        .iter()
        .filter(|a| a.pane != pane)
        .map(|a| {
            let s = session_map.get(&a.session);
            json!({
                "name": a.name,
                "role": a.role,
                "provider": a.provider,
                "model": a.model,
                "session": a.session.to_string(),
                "workspace": a.workspace.to_string(),
                "tab": s.and_then(|x| x.topology.as_ref()).map(|t| t.tab.to_string()),
                "pane": a.pane.to_string(),
                "worktree_path": a.worktree_path,
                "state": s.map(|x| state_label(&x.state)).unwrap_or("unknown"),
            })
        })
        .collect();

    let unread_messages = match client
        .call(RequestBody::ReadMessages {
            workspace,
            pane,
            unread_only: true,
            limit: Some(50),
        })
        .map_err(|e| runtime_err("daemon_error", e))?
    {
        ResponseBody::Messages { messages } => messages,
        _ => Vec::new(),
    };

    let waits = match client
        .call(RequestBody::ListWaits {
            workspace,
            waiter: None,
        })
        .map_err(|e| runtime_err("daemon_error", e))?
    {
        ResponseBody::Waits { waits } => waits,
        _ => Vec::new(),
    };

    let topo = self_session.as_ref().and_then(|s| s.topology.as_ref());
    let current = explicit_target.is_none();
    let metadata = |key: &str| std::env::var(key).ok().filter(|_| current);
    let bundle = metadata("POIMEN_SKILLS_DIR");
    let delivery = bundle
        .as_deref()
        .and_then(|dir| {
            poimen_daemon::adapters::read_bundle(runtime_dir, Path::new(dir), "delivery.json").ok()
        })
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .filter(|value| {
            self_agent.as_ref().is_some_and(|agent| {
                value["name"] == agent.name && value["role"].as_str() == agent.role.as_deref()
            })
        });
    Ok(json!({
        "delivery": delivery,
        "ok": true,
        "self": {
            "name": self_agent.as_ref().map(|a| a.name.clone()).or_else(|| metadata("POIMEN_AGENT_NAME")),
            "role": self_agent.as_ref().and_then(|a| a.role.clone()).or_else(|| metadata("POIMEN_ROLE")),
            "provider": self_agent.as_ref().and_then(|a| a.provider.clone()).or_else(|| metadata("POIMEN_VENDOR")),
            "model": self_agent.as_ref().and_then(|a| a.model.clone()).or_else(|| metadata("POIMEN_MODEL")),
            "worktree_path": self_agent.as_ref().and_then(|a| a.worktree_path.clone()).or_else(|| metadata("POIMEN_WORKTREE")),
            "session": self_session.as_ref().map(|s| s.id.to_string()),
            "machine": topo.map(|t| t.machine.to_string()).or_else(|| metadata("POIMEN_MACHINE_ID")),
            "workspace": workspace.to_string(),
            "tab": topo.map(|t| t.tab.to_string()).or_else(|| metadata("POIMEN_TAB_ID")),
            "pane": pane.to_string(),
            "socket": metadata("POIMEN_SOCKET"),
            "skills_dir": bundle,
            "permission_ceiling": metadata("POIMEN_PERMISSION_CEILING"),
            "read_only": metadata("POIMEN_READ_ONLY").as_deref() == Some("1"),
        },
        "peers": peers,
        "unread_count": unread_messages.len(),
        "unread_messages": unread_messages,
        "waits": waits,
    }))
}

/// Offline simulator in the same binary. Never executes task text or terminal input.
fn simulate(runtime: &Path, args: &[String]) -> Result<(), CliError> {
    use poimen_daemon::adapters::{GUIDE, TASK, read_bundle};
    use std::io::BufRead;
    let [flag, path] = args else {
        return Err(usage("expected --instructions PATH"));
    };
    let dir = std::env::var_os("POIMEN_SKILLS_DIR")
        .map(std::path::PathBuf::from)
        .ok_or_else(|| usage("simulator requires a managed role"))?;
    if flag != "--instructions" || Path::new(path) != dir.join(GUIDE) {
        return Err(usage("invalid instructions path"));
    }
    let file = |name| {
        read_bundle(runtime, &dir, name)
            .map_err(|e| runtime_err("instructions_error", e.to_string()))
    };
    let guide = String::from_utf8(file(GUIDE)?)
        .map_err(|e| runtime_err("instructions_error", e.to_string()))?;
    let task: Value = serde_json::from_slice(&file(TASK)?)
        .map_err(|e| runtime_err("instructions_error", e.to_string()))?;
    if !guide.contains("poimen agent whoami") {
        return Err(runtime_err("instructions_error", "missing discovery guide"));
    }
    // The holder may run before RegisterAgent commits. Wait for the real registration.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut identity = loop {
        let identity = agent_identity(runtime, &[])?;
        if identity["delivery"]["adapter"] == "simulator" {
            break identity;
        }
        if Instant::now() >= deadline {
            return Err(runtime_err(
                "registration_timeout",
                "simulator not registered",
            ));
        }
        thread::sleep(Duration::from_millis(20));
    };
    if dir.join("FLOW.json").is_file() {
        return crate::pattern_control::simulate(runtime);
    }
    let mut lines = std::io::stdin().lock().lines();
    loop {
        println!(
            "Agent {} role {}",
            identity["self"]["name"], identity["self"]["role"]
        );
        println!("Pane {}", identity["self"]["pane"]);
        for peer in identity["peers"].as_array().into_iter().flatten() {
            println!("Peer {}", peer["name"]);
        }
        for skill in identity["delivery"]["skills"]
            .as_array()
            .into_iter()
            .flatten()
        {
            println!(
                "Skill {} {} {}",
                skill["name"], skill["source"], skill["reasons"]
            );
        }
        println!("Objective {}", task["objective"]);
        println!("Simulator ready. Type whoami or exit.");
        match lines.next() {
            Some(Ok(line)) if line.trim() == "whoami" => identity = agent_identity(runtime, &[])?,
            Some(Ok(line)) if line.trim() != "exit" => continue,
            _ => return Ok(()),
        }
    }
}

fn run_agent_start(runtime_dir: &Path, args: &[String]) -> Result<(), CliError> {
    let mut name: Option<String> = None;
    let mut workspace: Option<WorkspaceId> = None;
    let mut tab: Option<TabId> = None;
    let mut provider: Option<String> = None;
    let mut account_sel: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut cmd_slice: &[String] = &[];
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--name" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--name requires an agent name"))?;
                name = Some(v.clone());
                i += 2;
            }
            "--workspace" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--workspace requires a workspace id"))?;
                workspace = Some(
                    v.parse()
                        .map_err(|e| usage(format!("invalid --workspace: {e}")))?,
                );
                i += 2;
            }
            "--tab" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--tab requires a tab id"))?;
                tab = Some(
                    v.parse()
                        .map_err(|e| usage(format!("invalid --tab: {e}")))?,
                );
                i += 2;
            }
            "--provider" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--provider requires a provider name"))?;
                provider = Some(v.clone());
                i += 2;
            }
            "--account" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--account requires an account alias or id"))?;
                account_sel = Some(v.clone());
                i += 2;
            }
            "--cwd" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--cwd requires a directory"))?;
                cwd = Some(v.clone());
                i += 2;
            }
            "--" => {
                cmd_slice = &args[i + 1..];
                break;
            }
            other => return Err(usage(format!("unknown agent start option {other:?}"))),
        }
    }
    let name = name.ok_or_else(|| usage("agent start requires --name <NAME>"))?;
    if account_sel.is_some() && provider.is_none() {
        return Err(usage("--account requires --provider <PROVIDER>"));
    }
    let (program, prog_args) = if let Some((first, rest)) = cmd_slice.split_first() {
        (first.clone(), rest.to_vec())
    } else {
        let shell = std::env::var("SHELL")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "sh".to_string());
        (shell, Vec::new())
    };

    let mut client = connect_daemon(runtime_dir)?;
    // Pre-check uniqueness before spawning a session when workspace is known.
    let target_ws = workspace.or_else(|| {
        std::env::var("POIMEN_WORKSPACE_ID")
            .ok()
            .and_then(|s| s.parse().ok())
    });
    if let Some(ws) = target_ws {
        let existing = list_agents(&mut client, Some(ws))?;
        if existing.iter().any(|a| a.name == name) {
            return Err(runtime_err(
                "duplicate_agent_name",
                format!("agent name {name:?} already exists in workspace {ws}"),
            ));
        }
    }

    let mut extra_env = std::collections::BTreeMap::new();
    let mut account_id: Option<String> = None;
    let mut account_out: Option<Value> = None;
    if let Some(prov) = provider.as_deref() {
        let cfg_root = poimen_config::config_root(
            std::env::var_os("XDG_CONFIG_HOME").as_deref(),
            std::env::var_os("HOME").as_deref(),
        )
        .map_err(|e| runtime_err("config_root_error", e.to_string()))?;
        let ws_str = target_ws.map(|w| w.to_string());
        let resolved = poimen_config::accounts::resolve(
            &cfg_root,
            prov,
            account_sel.as_deref(),
            ws_str.as_deref(),
        )
        .map_err(|code| {
            let hint = match code {
                "account_required" => format!(
                    "several {prov} accounts and none is the default: pass --account or run poimen account default ALIAS"
                ),
                "account_provider_mismatch" => format!("that account is not a {prov} account"),
                "account_unavailable" => "that account is unlinked".into(),
                _ => "check poimen account list".into(),
            };
            runtime_err(code, hint)
        })?;
        if let Some(acct) = resolved {
            match poimen_config::accounts::account_env(&acct) {
                Ok(Some((var, dir))) => {
                    extra_env.insert(var.to_string(), dir.display().to_string());
                }
                Ok(None) => {}
                Err(code) => {
                    return Err(runtime_err(
                        code,
                        format!("Poimen cannot select another {prov} profile"),
                    ));
                }
            }
            account_out = Some(json!({ "id": acct.id, "alias": acct.alias }));
            account_id = Some(acct.id);
        }
    }

    let created = match client
        .call(RequestBody::CreateAgent {
            policy: Box::new(poimen_protocol::coordination::AgentPolicy {
                name: name.clone(),
                provider: provider.clone(),
                role: None,
                model: None,
                worktree_path: None,
                can_spawn: false,
                read_only: false,
                permission_ceiling: "deny".into(),
                account: account_id,
            }),
            program,
            args: prog_args,
            cwd,
            workspace: target_ws,
            tab,
            extra_env,
        })
        .map_err(|e| runtime_err("daemon_error", e))?
    {
        ResponseBody::Created { info } => info,
        ResponseBody::Error { code, message } => return Err(daemon_err(code, &message)),
        other => {
            return Err(runtime_err(
                "unexpected_response",
                format!("unexpected create reply: {other:?}"),
            ));
        }
    };
    let topo = created
        .topology
        .ok_or_else(|| runtime_err("missing_topology", "created session lacks topology"))?;

    let child_pid = read_meta(&session_dir(runtime_dir, created.id))
        .ok()
        .map(|m| m.child_pid);
    print_json(
        &json!({"ok":true,"agent":{"name":name,"session":created.id.to_string(),
        "workspace":topo.workspace.to_string(),"tab":topo.tab.to_string(),"pane":topo.pane.to_string(),
        "provider":provider,"account":account_out,"child_pid":child_pid}}),
    );
    Ok(())
}

fn run_agent_list(runtime_dir: &Path, args: &[String]) -> Result<(), CliError> {
    let mut ws_filter: Option<WorkspaceId> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--workspace" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--workspace requires a workspace id"))?;
                ws_filter = Some(
                    v.parse()
                        .map_err(|e| usage(format!("invalid --workspace: {e}")))?,
                );
                i += 2;
            }
            other => return Err(usage(format!("unknown agent list option {other:?}"))),
        }
    }
    let mut client = connect_daemon(runtime_dir)?;
    let agents = list_agents(&mut client, ws_filter)?;
    let sessions = list_sessions(&mut client)?;
    let session_map: BTreeMap<SessionId, SessionInfo> =
        sessions.into_iter().map(|s| (s.id, s)).collect();
    let list: Vec<Value> = agents
        .into_iter()
        .map(|a| {
            let state = session_map
                .get(&a.session)
                .map(|s| state_label(&s.state))
                .unwrap_or("unknown");
            json!({
                "name": a.name,
                "session": a.session.to_string(),
                "workspace": a.workspace.to_string(),
                "tab": session_map
                    .get(&a.session)
                    .and_then(|s| s.topology.as_ref())
                    .map(|t| t.tab.to_string()),
                "pane": a.pane.to_string(),
                "provider": a.provider,
                "role": a.role,
                "model": a.model,
                "worktree_path": a.worktree_path,
                "state": state,
            })
        })
        .collect();
    print_json(&json!({ "ok": true, "agents": list }));
    Ok(())
}

fn run_agent_prompt(runtime_dir: &Path, args: &[String]) -> Result<(), CliError> {
    let Some(target) = args.first() else {
        return Err(usage(
            "usage: poimen agent prompt <NAME|PANE> <TEXT> [--wait] [--until <TEXT>] [--timeout-ms N] [--stall-ms N]",
        ));
    };
    let mut text: Option<String> = None;
    let mut wait = false;
    let mut until: Option<String> = None;
    let mut timeout_ms: u64 = 5_000;
    let mut stall_ms: u64 = 800;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--wait" => {
                wait = true;
                i += 1;
            }
            "--until" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--until requires a pattern"))?;
                until = Some(v.clone());
                wait = true;
                i += 2;
            }
            "--timeout-ms" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--timeout-ms requires milliseconds"))?;
                timeout_ms = v
                    .parse()
                    .map_err(|_| usage(format!("invalid --timeout-ms {v:?}")))?;
                i += 2;
            }
            "--stall-ms" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--stall-ms requires milliseconds"))?;
                stall_ms = v
                    .parse()
                    .map_err(|_| usage(format!("invalid --stall-ms {v:?}")))?;
                i += 2;
            }
            other if text.is_none() => {
                text = Some(other.to_owned());
                i += 1;
            }
            other => return Err(usage(format!("unexpected argument {other:?}"))),
        }
    }
    let prompt_text = text.ok_or_else(|| usage("agent prompt requires <TEXT>"))?;
    let mut client = connect_daemon(runtime_dir)?;
    let (info, pane, agent_name) = resolve_agent_or_pane(&mut client, target)?;

    // Reject if the agent is currently blocked waiting for approval.
    let (_, screen_text, _) = read_pane_text(runtime_dir, info.id, "visible", None)?;
    if looks_blocked_for_approval(&screen_text) {
        return Err(runtime_err(
            "agent_blocked",
            format!("agent on {pane} is waiting for approval; prompt rejected"),
        ));
    }

    // Atomically send bracketed paste + Enter in a single write.
    let payload = poimen_local::bracketed_paste(&prompt_text);
    let offset_before = holder_write(runtime_dir, info.id, payload)?;

    // Verify a turn started (output advanced) within the stall window.
    let stall_deadline = Instant::now() + Duration::from_millis(stall_ms);
    let started_offset = loop {
        let st = holder_status(runtime_dir, info.id)?;
        if st.output_offset > offset_before {
            break st.output_offset;
        }
        if Instant::now() >= stall_deadline {
            return Err(runtime_err(
                "agent_prompt_stalled",
                format!("no response from {pane} within {stall_ms}ms after sending prompt"),
            ));
        }
        thread::sleep(Duration::from_millis(20));
    };

    if wait {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            let (lines, recent, offset) = read_pane_text(runtime_dir, info.id, "recent", None)?;
            let (_, visible, _) = read_pane_text(runtime_dir, info.id, "visible", None)?;
            if let Some(ref marker) = until {
                if recent.contains(marker.as_str()) || visible.contains(marker.as_str()) {
                    print_json(&json!({
                        "ok": true,
                        "agent": agent_name,
                        "pane": pane.to_string(),
                        "session": info.id.to_string(),
                        "waited": true,
                        "matched": marker,
                        "output_offset": offset,
                        "lines": lines,
                    }));
                    return Ok(());
                }
            } else {
                // Short settle check when waiting without an explicit `--until` marker.
                thread::sleep(Duration::from_millis(80));
                let st = holder_status(runtime_dir, info.id)?;
                if st.output_offset == offset {
                    print_json(&json!({
                        "ok": true,
                        "agent": agent_name,
                        "pane": pane.to_string(),
                        "session": info.id.to_string(),
                        "waited": true,
                        "output_offset": offset,
                        "lines": lines,
                    }));
                    return Ok(());
                }
            }
            if Instant::now() >= deadline {
                return Err(runtime_err(
                    "timeout",
                    format!("timed out after {timeout_ms}ms waiting for agent on {pane}"),
                ));
            }
            thread::sleep(Duration::from_millis(25));
        }
    }

    print_json(&json!({
        "ok": true,
        "agent": agent_name,
        "pane": pane.to_string(),
        "session": info.id.to_string(),
        "waited": false,
        "output_offset": started_offset,
    }));
    Ok(())
}

fn run_agent_wait(runtime_dir: &Path, args: &[String]) -> Result<(), CliError> {
    let Some(target) = args.first() else {
        return Err(usage(
            "usage: poimen agent wait <NAME|PANE> [--until <TEXT>] [--timeout-ms N]",
        ));
    };
    let mut until: Option<String> = None;
    let mut timeout_ms: u64 = 5_000;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--until" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--until requires a pattern"))?;
                until = Some(v.clone());
                i += 2;
            }
            "--timeout-ms" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--timeout-ms requires milliseconds"))?;
                timeout_ms = v
                    .parse()
                    .map_err(|_| usage(format!("invalid --timeout-ms {v:?}")))?;
                i += 2;
            }
            other => return Err(usage(format!("unknown agent wait option {other:?}"))),
        }
    }
    let mut client = connect_daemon(runtime_dir)?;
    let (info, pane, agent_name) = resolve_agent_or_pane(&mut client, target)?;
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        let (_, recent, offset) = read_pane_text(runtime_dir, info.id, "recent", None)?;
        let (_, visible, _) = read_pane_text(runtime_dir, info.id, "visible", None)?;
        if let Some(ref marker) = until {
            if recent.contains(marker.as_str()) || visible.contains(marker.as_str()) {
                print_json(&json!({
                    "ok": true,
                    "agent": agent_name,
                    "pane": pane.to_string(),
                    "session": info.id.to_string(),
                    "matched": marker,
                    "output_offset": offset,
                }));
                return Ok(());
            }
        } else {
            let st = holder_status(runtime_dir, info.id)?;
            if st.exit.is_some() {
                print_json(&json!({
                    "ok": true,
                    "agent": agent_name,
                    "pane": pane.to_string(),
                    "session": info.id.to_string(),
                    "exited": true,
                    "output_offset": st.output_offset,
                }));
                return Ok(());
            }
        }
        if Instant::now() >= deadline {
            return Err(runtime_err(
                "timeout",
                format!("timed out after {timeout_ms}ms waiting for {target}"),
            ));
        }
        thread::sleep(Duration::from_millis(25));
    }
}

fn run_agent_read(runtime_dir: &Path, args: &[String]) -> Result<(), CliError> {
    let Some(target) = args.first() else {
        return Err(usage(
            "usage: poimen agent read <NAME|PANE> [--mode visible|recent|unwrapped] [--lines N]",
        ));
    };
    let mut mode = "visible".to_string();
    let mut max_lines: Option<usize> = None;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--mode" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--mode requires visible, recent, or unwrapped"))?;
                mode = v.clone();
                i += 2;
            }
            "--lines" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--lines requires a number"))?;
                max_lines = Some(
                    v.parse()
                        .map_err(|_| usage(format!("invalid --lines {v:?}")))?,
                );
                i += 2;
            }
            other => return Err(usage(format!("unknown agent read option {other:?}"))),
        }
    }
    let mut client = connect_daemon(runtime_dir)?;
    let (info, pane, agent_name) = resolve_agent_or_pane(&mut client, target)?;
    let (lines, text, output_offset) = read_pane_text(runtime_dir, info.id, &mode, max_lines)?;
    print_json(&json!({
        "ok": true,
        "agent": agent_name,
        "pane": pane.to_string(),
        "session": info.id.to_string(),
        "mode": mode,
        "lines": lines,
        "text": text,
        "output_offset": output_offset,
    }));
    Ok(())
}

fn run_agent_send(runtime_dir: &Path, args: &[String]) -> Result<(), CliError> {
    let mut from_raw: Option<String> = None;
    let mut to_raw: Option<String> = None;
    let mut workspace: Option<WorkspaceId> = None;
    let mut kind = MessageKindInfo::Brief;
    let mut payload: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--from" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--from requires a pane id or agent name"))?;
                from_raw = Some(v.clone());
                i += 2;
            }
            "--to" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--to requires a pane id or agent name"))?;
                to_raw = Some(v.clone());
                i += 2;
            }
            "--workspace" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--workspace requires a workspace id"))?;
                workspace = Some(
                    v.parse()
                        .map_err(|e| usage(format!("invalid --workspace: {e}")))?,
                );
                i += 2;
            }
            "--kind" => {
                let v = args.get(i + 1).ok_or_else(|| {
                    usage("--kind requires brief|update|deliverable|question|system")
                })?;
                kind = match v.as_str() {
                    "brief" => MessageKindInfo::Brief,
                    "update" => MessageKindInfo::Update,
                    "deliverable" => MessageKindInfo::Deliverable,
                    "question" => MessageKindInfo::Question,
                    "system" => MessageKindInfo::System,
                    other => return Err(usage(format!("invalid --kind {other:?}"))),
                };
                i += 2;
            }
            other if payload.is_none() => {
                payload = Some(other.to_owned());
                i += 1;
            }
            other => return Err(usage(format!("unexpected argument {other:?}"))),
        }
    }
    let payload = payload.ok_or_else(|| usage("agent send requires <PAYLOAD>"))?;
    let mut client = connect_daemon(runtime_dir)?;
    let from = match from_raw.as_deref() {
        Some("--current") | None => current_pane_from_env()?,
        Some(raw) => resolve_pane_ref(&mut client, raw)?,
    };
    let to = match to_raw.as_deref() {
        Some(raw) => Some(resolve_pane_ref(&mut client, raw)?),
        None => None,
    };
    let workspace = workspace.unwrap_or_else(|| from.workspace());
    match client
        .call(RequestBody::SendMessage {
            workspace,
            from,
            to,
            kind,
            payload,
        })
        .map_err(|e| runtime_err("daemon_error", e))?
    {
        ResponseBody::MessageSent { message } => {
            print_json(&json!({ "ok": true, "message": message }));
            Ok(())
        }
        ResponseBody::Error { code, message } => Err(daemon_err(code, &message)),
        other => Err(runtime_err(
            "unexpected_response",
            format!("unexpected send_message reply: {other:?}"),
        )),
    }
}

fn run_agent_inbox(runtime_dir: &Path, args: &[String]) -> Result<(), CliError> {
    let mut pane_raw: Option<String> = None;
    let mut workspace: Option<WorkspaceId> = None;
    let mut unread_only = false;
    let mut limit: Option<u32> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--pane" | "--agent" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--pane requires a pane id or agent name"))?;
                pane_raw = Some(v.clone());
                i += 2;
            }
            "--current" => {
                pane_raw = None;
                i += 1;
            }
            "--workspace" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--workspace requires a workspace id"))?;
                workspace = Some(
                    v.parse()
                        .map_err(|e| usage(format!("invalid --workspace: {e}")))?,
                );
                i += 2;
            }
            "--unread" => {
                unread_only = true;
                i += 1;
            }
            "--limit" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--limit requires a number"))?;
                limit = Some(
                    v.parse()
                        .map_err(|_| usage(format!("invalid --limit {v:?}")))?,
                );
                i += 2;
            }
            other => return Err(usage(format!("unknown agent inbox option {other:?}"))),
        }
    }
    let mut client = connect_daemon(runtime_dir)?;
    let pane = match pane_raw.as_deref() {
        Some(raw) => resolve_pane_ref(&mut client, raw)?,
        None => current_pane_from_env()?,
    };
    let workspace = workspace.unwrap_or_else(|| pane.workspace());
    match client
        .call(RequestBody::ReadMessages {
            workspace,
            pane,
            unread_only,
            limit,
        })
        .map_err(|e| runtime_err("daemon_error", e))?
    {
        ResponseBody::Messages { messages } => {
            print_json(&json!({ "ok": true, "messages": messages }));
            Ok(())
        }
        ResponseBody::Error { code, message } => Err(daemon_err(code, &message)),
        other => Err(runtime_err(
            "unexpected_response",
            format!("unexpected read_messages reply: {other:?}"),
        )),
    }
}

fn run_agent_ack(runtime_dir: &Path, args: &[String]) -> Result<(), CliError> {
    let Some(message_id) = args.first() else {
        return Err(usage(
            "usage: poimen agent ack <MSG_ID> [--pane <PANE|AGENT> | --current]",
        ));
    };
    let mut pane_raw: Option<String> = None;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--pane" | "--agent" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--pane requires a pane id or agent name"))?;
                pane_raw = Some(v.clone());
                i += 2;
            }
            "--current" => {
                pane_raw = None;
                i += 1;
            }
            other => return Err(usage(format!("unknown agent ack option {other:?}"))),
        }
    }
    let mut client = connect_daemon(runtime_dir)?;
    let pane = match pane_raw.as_deref() {
        Some(raw) => resolve_pane_ref(&mut client, raw)?,
        None => current_pane_from_env()?,
    };
    match client
        .call(RequestBody::AckMessage {
            message_id: message_id.clone(),
            pane,
        })
        .map_err(|e| runtime_err("daemon_error", e))?
    {
        ResponseBody::MessageAcked { message_id } => {
            print_json(&json!({ "ok": true, "message_id": message_id }));
            Ok(())
        }
        ResponseBody::Error { code, message } => Err(daemon_err(code, &message)),
        other => Err(runtime_err(
            "unexpected_response",
            format!("unexpected ack_message reply: {other:?}"),
        )),
    }
}

fn run_agent_register_wait(runtime_dir: &Path, args: &[String]) -> Result<(), CliError> {
    let mut waiter_raw: Option<String> = None;
    let mut workspace: Option<WorkspaceId> = None;
    let mut awaited_raw: Vec<String> = Vec::new();
    let mut reason: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--waiter" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--waiter requires a pane id or agent name"))?;
                waiter_raw = Some(v.clone());
                i += 2;
            }
            "--workspace" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--workspace requires a workspace id"))?;
                workspace = Some(
                    v.parse()
                        .map_err(|e| usage(format!("invalid --workspace: {e}")))?,
                );
                i += 2;
            }
            "--await" => {
                let v = args.get(i + 1).ok_or_else(|| {
                    usage("--await requires comma-separated pane ids or agent names")
                })?;
                awaited_raw.extend(v.split(',').filter(|s| !s.is_empty()).map(str::to_owned));
                i += 2;
            }
            "--reason" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--reason requires text"))?;
                reason = Some(v.clone());
                i += 2;
            }
            other => return Err(usage(format!("unknown register-wait option {other:?}"))),
        }
    }
    let reason = reason.ok_or_else(|| usage("register-wait requires --reason <TEXT>"))?;
    if awaited_raw.is_empty() {
        return Err(usage("register-wait requires --await <PANE|AGENT>[,...]"));
    }
    let mut client = connect_daemon(runtime_dir)?;
    let waiter = match waiter_raw.as_deref() {
        Some(raw) => resolve_pane_ref(&mut client, raw)?,
        None => current_pane_from_env()?,
    };
    let workspace = workspace.unwrap_or_else(|| waiter.workspace());
    let awaited: Vec<String> = awaited_raw
        .into_iter()
        .map(|entry| {
            resolve_pane_ref(&mut client, &entry)
                .map(|p| p.to_string())
                .unwrap_or(entry)
        })
        .collect();
    match client
        .call(RequestBody::RegisterWait {
            workspace,
            waiter,
            awaited,
            reason,
        })
        .map_err(|e| runtime_err("daemon_error", e))?
    {
        ResponseBody::WaitRegistered { wait } => {
            print_json(&json!({ "ok": true, "wait": wait }));
            Ok(())
        }
        ResponseBody::Error { code, message } => Err(daemon_err(code, &message)),
        other => Err(runtime_err(
            "unexpected_response",
            format!("unexpected register_wait reply: {other:?}"),
        )),
    }
}

fn run_agent_update_wait(
    runtime_dir: &Path,
    args: &[String],
    resolve: bool,
) -> Result<(), CliError> {
    let Some(wait_id) = args.first() else {
        return Err(usage(if resolve {
            "usage: poimen agent resolve-wait <WAIT_ID> --summary <TEXT>"
        } else {
            "usage: poimen agent cancel-wait <WAIT_ID> --reason <TEXT>"
        }));
    };
    let flag = if resolve { "--summary" } else { "--reason" };
    let mut text: Option<String> = None;
    let mut i = 1;
    while i < args.len() {
        if args[i] == flag {
            let v = args
                .get(i + 1)
                .ok_or_else(|| usage(format!("{flag} requires text")))?;
            text = Some(v.clone());
            i += 2;
        } else {
            return Err(usage(format!("unknown option {:?}", args[i])));
        }
    }
    let text = text.ok_or_else(|| usage(format!("missing {flag} <TEXT>")))?;
    let mut client = connect_daemon(runtime_dir)?;
    let req = if resolve {
        RequestBody::ResolveWait {
            wait_id: wait_id.clone(),
            summary: text,
        }
    } else {
        RequestBody::CancelWait {
            wait_id: wait_id.clone(),
            reason: text,
        }
    };
    match client
        .call(req)
        .map_err(|e| runtime_err("daemon_error", e))?
    {
        ResponseBody::WaitUpdated { wait } => {
            print_json(&json!({ "ok": true, "wait": wait }));
            Ok(())
        }
        ResponseBody::Error { code, message } => Err(daemon_err(code, &message)),
        other => Err(runtime_err(
            "unexpected_response",
            format!("unexpected wait update reply: {other:?}"),
        )),
    }
}

fn run_agent_waits(runtime_dir: &Path, args: &[String]) -> Result<(), CliError> {
    let mut workspace: Option<WorkspaceId> = None;
    let mut waiter_raw: Option<String> = None;
    let mut use_current = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--workspace" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--workspace requires a workspace id"))?;
                workspace = Some(
                    v.parse()
                        .map_err(|e| usage(format!("invalid --workspace: {e}")))?,
                );
                i += 2;
            }
            "--waiter" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| usage("--waiter requires a pane id or agent name"))?;
                waiter_raw = Some(v.clone());
                use_current = false;
                i += 2;
            }
            "--current" => {
                use_current = true;
                waiter_raw = None;
                i += 1;
            }
            other => return Err(usage(format!("unknown agent waits option {other:?}"))),
        }
    }
    let mut client = connect_daemon(runtime_dir)?;
    let waiter = if let Some(ref raw) = waiter_raw {
        Some(resolve_pane_ref(&mut client, raw)?)
    } else if use_current {
        Some(current_pane_from_env()?)
    } else {
        None
    };
    let workspace = match workspace {
        Some(w) => w,
        None => match waiter {
            Some(p) => p.workspace(),
            None => current_workspace_from_env()?,
        },
    };
    match client
        .call(RequestBody::ListWaits { workspace, waiter })
        .map_err(|e| runtime_err("daemon_error", e))?
    {
        ResponseBody::Waits { waits } => {
            print_json(&json!({ "ok": true, "waits": waits }));
            Ok(())
        }
        ResponseBody::Error { code, message } => Err(daemon_err(code, &message)),
        other => Err(runtime_err(
            "unexpected_response",
            format!("unexpected list_waits reply: {other:?}"),
        )),
    }
}

pub(crate) fn run_policy(runtime: &Path, args: &[String], compiled: &str) -> Result<(), CliError> {
    let invalid =
        || usage("policy [ESTIMATE_MIB BUDGET_MIB] requires two positive 32-bit integers");
    let positive = |s: &str| s.parse::<u32>().ok().filter(|n| *n > 0).ok_or_else(invalid);
    let (estimate_mib, budget_mib) = match args {
        [] => (64, 1024),
        [estimate, budget] => (positive(estimate)?, positive(budget)?),
        _ => return Err(invalid()),
    };
    match connect_daemon(runtime)?
        .call(RequestBody::PolicyProbe {
            estimate_mib,
            budget_mib,
        })
        .map_err(|e| runtime_err("daemon_error", e))?
    {
        ResponseBody::PolicyProbe {
            active,
            decision,
            reason,
        } => {
            print_json(&json!({
                "ok": true, "compiled": compiled, "active": active,
                "probe": {"role":"worker", "estimate_mib":estimate_mib, "budget_mib":budget_mib,
                          "decision":decision, "reason":reason}
            }));
            Ok(())
        }
        ResponseBody::Error { code, message } => Err(daemon_err(code, &message)),
        other => Err(runtime_err(
            "unexpected_response",
            format!("unexpected policy reply: {other:?}"),
        )),
    }
}

/// Read-only access to the negotiated resource API. Keep large list pages
/// separate so a pipe does not need to hold the full SQLite view in RAM.
pub fn run_control(runtime: &Path, args: &[String]) -> Result<(), CliError> {
    use poimen_sdk::{
        ControlClient,
        control::{Next, Operation, Reply, Selector},
    };
    use std::io::Write;
    let help = || {
        usage(
            "poimen control capabilities | list WORKSPACE | get WORKSPACE UID | watch WORKSPACE CURSOR\n  | attention WORKSPACE | read WORKSPACE UID",
        )
    };
    let workspace = |arg: &str| {
        arg.parse::<WorkspaceId>()
            .map(|id| id.to_string())
            .map_err(|_| help())
    };
    let attention = args.first().is_some_and(|cmd| cmd == "attention");
    let selector = |arg: &str| -> Result<_, CliError> {
        Ok(Selector {
            workspace: workspace(arg)?,
            kind: attention.then(|| "Attention".into()),
            ..Default::default()
        })
    };
    let op = match args {
        [cmd] if cmd == "capabilities" => None,
        [cmd, w] if cmd == "list" || cmd == "attention" => Some(Operation::ListResources {
            selector: selector(w)?,
            continuation: None,
        }),
        [cmd, w, uid] if cmd == "get" => Some(Operation::GetResource {
            workspace: workspace(w)?,
            uid: uid.parse().map_err(|_| help())?,
        }),
        [cmd, w, uid] if cmd == "read" => Some(Operation::AttentionRead {
            workspace: workspace(w)?,
            uid: uid.parse().map_err(|_| help())?,
        }),
        [cmd, w, cursor] if cmd == "watch" => Some(Operation::Watch {
            selector: selector(w)?,
            cursor: cursor.clone(),
            watch_id: uuid::Uuid::now_v7(),
            wait_ms: poimen_protocol::v2::MAX_WAIT_MS,
        }),
        _ => return Err(help()),
    };
    let map_error = control_error;
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut client = ControlClient::connect_until(&poimen_daemon::socket_path(runtime), deadline)
        .map_err(map_error)?;
    let Some(mut op) = op else {
        print_json(
            &json!({"ok":true,"version":client.protocol_version(),"capabilities":client.capabilities()}),
        );
        return Ok(());
    };
    let mut output = std::io::stdout().lock();
    loop {
        let response = client.call_until(op, deadline).map_err(map_error)?;
        serde_json::to_writer(&mut output, &response)
            .map_err(|e| runtime_err("output_error", e.to_string()))?;
        writeln!(output).map_err(|e| runtime_err("output_error", e.to_string()))?;
        let Reply::Resources { page } = response else {
            return Ok(());
        };
        let Next::Continue(token) = page.next else {
            return Ok(());
        };
        op = Operation::ListResources {
            selector: selector(&args[1])?,
            continuation: Some(token),
        };
    }
}

pub(crate) fn control_error(e: poimen_sdk::ControlError) -> CliError {
    use poimen_sdk::ControlError;
    let code = match &e {
        ControlError::Transport(poimen_sdk::SdkError::Daemon { code, message }) => {
            return daemon_err(*code, message);
        }
        ControlError::Transport(_) => "connection_error",
        ControlError::UnsupportedVersion { .. } => "unsupported_version",
        ControlError::MissingCapability(_) => "unsupported_capability",
        ControlError::Answered(_) => "conflict",
        ControlError::InvalidReply => "unexpected_response",
        ControlError::DeadlineExpired => "deadline_expired",
        ControlError::Rejected { code, message } => return runtime_err(code, message),
    };
    runtime_err(code, e.to_string())
}
