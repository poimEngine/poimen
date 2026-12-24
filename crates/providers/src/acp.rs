//! Agent Client Protocol v1 as Poimen speaks it. This file only translates
//! lines. Whoever owns the process moves them and stops the agent on a fault.
use poimen_domain::thread::{AgentEvent, Ending, ItemKind, MAX_ITEM_NAME};
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub const PROTOCOL_VERSION: u64 = 1;
/// Tool output that waits for its tools to finish, in one turn.
const MAX_WAITING: usize = 32 * 1024 * 1024;

/// The agent cannot be used any more. These texts are fixed because the words
/// of an agent can contain credentials.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    Version,
    Mode,
    Message,
    TooLarge,
    /// It answered a request before the first prompt with this error.
    Refused(i64),
    Ended,
}

impl Fault {
    pub fn code(self) -> &'static str {
        match self {
            Self::Version => "agent_version",
            Self::Mode => "agent_mode",
            Self::Message => "agent_message",
            Self::TooLarge => "agent_message_too_large",
            Self::Refused(_) => "agent_refused",
            Self::Ended => "agent_ended",
        }
    }

    /// How the active turn ends.
    pub fn events(self) -> Vec<AgentEvent> {
        failure(&self.to_string())
    }
}

impl std::fmt::Display for Fault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Version => "The agent does not speak ACP version 1.",
            Self::Mode => "The agent did not confirm or did not keep its permission mode.",
            Self::Message => "The agent sent a message that Poimen does not understand.",
            Self::TooLarge => "The agent sent more than Poimen accepts.",
            Self::Refused(code) => {
                return write!(f, "The agent refused to start with error {code}.");
            }
            Self::Ended => "The agent ended before its turn.",
        })
    }
}

/// End the active turn with this error. Never pass it the words of the agent.
pub fn failure(text: &str) -> Vec<AgentEvent> {
    let item = || "error".to_string();
    vec![
        AgentEvent::Open {
            item: item(),
            kind: ItemKind::Error,
            of: None,
        },
        AgentEvent::Text {
            item: item(),
            text: text.into(),
        },
        AgentEvent::Close {
            item: item(),
            ending: Ending::Failed,
        },
        AgentEvent::EndTurn(Ending::Failed),
    ]
}

/// What one line of the agent means.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Step {
    pub events: Vec<AgentEvent>,
    /// Lines for the agent, without the line break.
    pub send: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Initialize,
    NewSession,
    SetMode,
    Ready,
    Prompt { cancelled: bool },
}

struct Tool {
    title: String,
    output: String,
}

/// What was opened in the current turn.
#[derive(Default)]
struct Turn {
    /// Numbers the items to which the agent gives no name.
    items: u64,
    message: Option<(String, Option<String>)>,
    thinking: bool,
    /// `None` when the tool has finished.
    tools: BTreeMap<String, Option<Tool>>,
}

/// One connection with one session.
pub struct Acp {
    cwd: String,
    mode: String,
    session: String,
    phase: Phase,
    /// The request that moves the phase. There is never more than one waiting.
    request: u64,
    /// The number of the last request of any kind.
    last: u64,
    turn: Turn,
    /// Whether the agent takes corrections in the middle of a turn.
    steering: bool,
    /// Corrections without an answer. `None` once their turn is over.
    steers: BTreeMap<u64, Option<String>>,
}

fn request(id: u64, method: &str, params: Value) -> String {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string()
}

fn text<'a>(value: &'a Value, key: &str) -> Result<&'a str, Fault> {
    value[key].as_str().ok_or(Fault::Message)
}

/// The words of one content block. The bytes of images and audio are not kept.
fn block(content: &Value) -> Result<String, Fault> {
    Ok(match text(content, "type")? {
        "text" => text(content, "text")?.into(),
        "resource_link" => text(content, "uri")?.into(),
        "resource" => match content["resource"]["text"].as_str() {
            Some(text) => text.into(),
            None => "[binary resource omitted]".into(),
        },
        "image" => "[image omitted]".into(),
        "audio" => "[audio omitted]".into(),
        _ => return Err(Fault::Message),
    })
}

fn tool_output(content: &[Value]) -> Result<String, Fault> {
    let parts = content.iter().map(|part| match text(part, "type")? {
        "content" => block(&part["content"]),
        "diff" => Ok(format!(
            "{}\n{}",
            text(part, "path")?,
            text(part, "newText")?
        )),
        _ => Err(Fault::Message),
    });
    Ok(parts.collect::<Result<Vec<_>, _>>()?.join("\n"))
}

impl Acp {
    /// The first line to send. `mode` is one of the modes of the agent, and no
    /// prompt is possible until the agent confirms it.
    pub fn start(cwd: &str, mode: &str) -> (Self, String) {
        let mut acp = Self {
            cwd: cwd.into(),
            mode: mode.into(),
            session: String::new(),
            phase: Phase::Initialize,
            request: 0,
            last: 0,
            turn: Turn::default(),
            steering: false,
            steers: BTreeMap::new(),
        };
        // Neither files nor terminals are offered: the agent uses its own tools.
        let first = acp.ask(
            "initialize",
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "clientCapabilities": {},
                "clientInfo": {"name": "poimen", "version": env!("CARGO_PKG_VERSION")},
            }),
        );
        (acp, first)
    }

    pub fn ready(&self) -> bool {
        self.phase == Phase::Ready
    }

    /// `None` unless the agent is ready.
    pub fn prompt(&mut self, message: &str) -> Option<String> {
        if !self.ready() {
            return None;
        }
        self.phase = Phase::Prompt { cancelled: false };
        self.turn = Turn::default();
        let prompt = json!([{"type": "text", "text": message}]);
        let params = json!({"sessionId": self.session, "prompt": prompt});
        Some(self.ask("session/prompt", params))
    }

    /// Ask the agent to stop its turn. The turn goes on until it answers.
    pub fn cancel(&mut self) -> Option<String> {
        if self.phase != (Phase::Prompt { cancelled: false }) {
            return None;
        }
        self.phase = Phase::Prompt { cancelled: true };
        let params = json!({"sessionId": self.session});
        Some(json!({"jsonrpc": "2.0", "method": "session/cancel", "params": params}).to_string())
    }

    /// Whether a correction can be sent now or in the next turn. It is known
    /// only once the agent is ready.
    pub fn steering(&self) -> bool {
        self.steering
    }

    /// Add `message` to the turn in progress. The agent answers by closing
    /// `item`, which the caller has opened. `None` when it cannot take it.
    pub fn steer(&mut self, item: &str, message: &str) -> Option<String> {
        if !self.steering || self.phase != (Phase::Prompt { cancelled: false }) {
            return None;
        }
        self.last += 1;
        self.steers.insert(self.last, Some(item.into()));
        let params = json!({
            "sessionId": self.session,
            "prompt": [{"type": "text", "text": message}],
            // Without a turn it must not start one that nobody follows.
            "_meta": {"steering": {"idleBehavior": "promptRequired"}},
        });
        Some(request(self.last, "_session/steering", params))
    }

    fn ask(&mut self, method: &str, params: Value) -> String {
        self.last += 1;
        self.request = self.last;
        request(self.request, method, params)
    }

    fn steered(
        &mut self,
        id: u64,
        message: &Value,
        events: &mut Vec<AgentEvent>,
    ) -> Result<(), Fault> {
        let item = self.steers.remove(&id).flatten();
        let ending = match message["result"]["outcome"].as_str() {
            Some("injected") => Ending::Done,
            Some("promptRequired") => Ending::Failed,
            None if message["error"]["code"].is_i64() => Ending::Failed,
            // It may have started a turn on its own.
            _ => return Err(Fault::Message),
        };
        events.extend(item.map(|item| AgentEvent::Close { item, ending }));
        Ok(())
    }

    /// Read one line. After a fault nothing more can be read.
    pub fn receive(&mut self, line: &[u8]) -> Result<Step, Fault> {
        let message: Value = serde_json::from_slice(line).map_err(|_| Fault::Message)?;
        let mut step = Step::default();
        match (message["method"].as_str(), message.get("id")) {
            (Some(method), Some(id)) => {
                if !(id.is_string() || id.is_number()) {
                    return Err(Fault::Message);
                }
                let answer = self.requested(method, &message["params"], &mut step.events)?;
                let mut reply = json!({"jsonrpc": "2.0", "id": id});
                let (key, value) = match answer {
                    Some(result) => ("result", result),
                    None => (
                        "error",
                        json!({"code": -32601, "message": "Method not found"}),
                    ),
                };
                reply[key] = value;
                step.send.push(reply.to_string());
            }
            (Some("session/update"), None) => {
                let params = &message["params"];
                self.in_session(params)?;
                self.updated(&params["update"], &mut step.events)?;
            }
            // Extensions and messages about the transport can be ignored.
            (Some(method), None) if method.starts_with(['_', '$']) => {}
            (None, Some(id)) if id.as_u64() == Some(self.request) => {
                self.answered(&message, &mut step)?
            }
            (None, Some(id)) if id.as_u64().is_some_and(|id| self.steers.contains_key(&id)) => {
                let id = id.as_u64().unwrap_or_default();
                self.steered(id, &message, &mut step.events)?
            }
            _ => return Err(Fault::Message),
        }
        Ok(step)
    }

    fn in_session(&self, params: &Value) -> Result<(), Fault> {
        // An update can arrive before the answer that names the session.
        if self.session.is_empty() || text(params, "sessionId")? == self.session {
            return Ok(());
        }
        Err(Fault::Message)
    }

    fn answered(&mut self, message: &Value, step: &mut Step) -> Result<(), Fault> {
        let error = match message.get("error") {
            Some(error) => Some(error["code"].as_i64().ok_or(Fault::Message)?),
            None => None,
        };
        let result = &message["result"];
        if error.is_none() && !result.is_object() && self.phase != Phase::SetMode {
            return Err(Fault::Message);
        }
        match (self.phase, error) {
            (Phase::SetMode, Some(_)) => return Err(Fault::Mode),
            (Phase::Prompt { .. }, Some(code)) => {
                self.phase = Phase::Ready;
                self.steers.values_mut().for_each(|item| *item = None);
                step.events
                    .extend(failure(&format!("The agent answered with error {code}.")));
            }
            (_, Some(code)) => return Err(Fault::Refused(code)),
            (Phase::Initialize, None) => {
                if result["protocolVersion"].as_u64() != Some(PROTOCOL_VERSION) {
                    return Err(Fault::Version);
                }
                self.steering = result["_meta"]["steering"]["supported"] == true;
                self.phase = Phase::NewSession;
                let params = json!({"cwd": self.cwd, "mcpServers": []});
                step.send.push(self.ask("session/new", params));
            }
            (Phase::NewSession, None) => {
                let session = text(result, "sessionId")?;
                if session.is_empty() || session.len() > MAX_ITEM_NAME {
                    return Err(Fault::Message);
                }
                self.session = session.into();
                let modes = result["modes"]["availableModes"].as_array();
                if !modes.is_some_and(|m| m.iter().any(|m| m["id"] == *self.mode)) {
                    return Err(Fault::Mode);
                }
                step.events
                    .push(AgentEvent::ProviderSession(session.into()));
                self.phase = Phase::SetMode;
                let params = json!({"sessionId": self.session, "modeId": self.mode});
                step.send.push(self.ask("session/set_mode", params));
            }
            (Phase::SetMode, None) if message.get("result").is_some() => self.phase = Phase::Ready,
            (Phase::Prompt { cancelled }, None) => {
                self.phase = Phase::Ready;
                self.finish(text(result, "stopReason")?, cancelled, &mut step.events)?;
            }
            _ => return Err(Fault::Message),
        }
        Ok(())
    }

    fn finish(
        &mut self,
        reason: &str,
        cancelled: bool,
        events: &mut Vec<AgentEvent>,
    ) -> Result<(), Fault> {
        // The end of the turn closes them. A late answer changes nothing.
        let steers: Vec<_> = self.steers.values_mut().filter_map(Option::take).collect();
        let failed = match reason {
            "end_turn" => None,
            "cancelled" if cancelled => {
                events.push(AgentEvent::EndTurn(Ending::Cancelled));
                return Ok(());
            }
            "cancelled" => Some("The agent cancelled a turn that nobody cancelled."),
            "max_tokens" => Some("The agent reached its token limit."),
            "max_turn_requests" => Some("The agent reached its limit of requests in a turn."),
            "refusal" => Some("The agent refused to continue."),
            _ => return Err(Fault::Message),
        };
        if let Some(text) = failed {
            events.extend(failure(text));
            return Ok(());
        }
        // Neither a tool that never reported its end nor a correction that the
        // agent did not confirm ended well.
        let ending = Ending::Failed;
        events.extend(
            steers
                .into_iter()
                .map(|item| AgentEvent::Close { item, ending }),
        );
        for (id, tool) in &self.turn.tools {
            if tool.is_some() {
                let item = format!("tool:{id}");
                events.push(AgentEvent::Close { item, ending });
            }
        }
        events.push(AgentEvent::EndTurn(Ending::Done));
        Ok(())
    }

    fn in_turn(&self) -> bool {
        matches!(self.phase, Phase::Prompt { .. })
    }

    /// Answer a request of the agent. `None` means that there is no such method.
    fn requested(
        &mut self,
        method: &str,
        params: &Value,
        events: &mut Vec<AgentEvent>,
    ) -> Result<Option<Value>, Fault> {
        if method.starts_with('_') {
            return Ok(None);
        }
        let permission = method == "session/request_permission";
        if !permission && !method.starts_with("fs/") && !method.starts_with("terminal/") {
            return Err(Fault::Message);
        }
        self.in_session(params)?;
        let options = params["options"].as_array();
        if permission && options.is_none() {
            return Err(Fault::Message);
        }
        if self.in_turn() {
            self.pause(events);
            let title = params["toolCall"]["title"].as_str();
            let text = title.filter(|_| permission).unwrap_or(method);
            self.whole(
                "request",
                ItemKind::Request,
                text.into(),
                Ending::Failed,
                events,
            );
        }
        // Nobody can be asked yet, and Poimen never approves for the user.
        let reject = (self.phase == Phase::Prompt { cancelled: false })
            .then(|| options?.iter().find(|o| o["kind"] == "reject_once"))
            .flatten();
        Ok(permission.then(|| match reject.map(|o| &o["optionId"]) {
            Some(id) => json!({"outcome": {"outcome": "selected", "optionId": id}}),
            None => json!({"outcome": {"outcome": "cancelled"}}),
        }))
    }

    /// Add an item that is complete.
    fn whole(
        &mut self,
        name: &str,
        kind: ItemKind,
        text: String,
        ending: Ending,
        events: &mut Vec<AgentEvent>,
    ) {
        self.turn.items += 1;
        let item = format!("{name}-{}", self.turn.items);
        events.push(AgentEvent::Open {
            item: item.clone(),
            kind,
            of: None,
        });
        if !text.is_empty() {
            let item = item.clone();
            events.push(AgentEvent::Text { item, text });
        }
        events.push(AgentEvent::Close { item, ending });
    }

    /// Something else follows, so the message before it is complete.
    fn pause(&mut self, events: &mut Vec<AgentEvent>) {
        self.turn.thinking = false;
        if let Some((item, _)) = self.turn.message.take() {
            let ending = Ending::Done;
            events.push(AgentEvent::Close { item, ending });
        }
    }

    fn keeps_mode(&self, mode: &Value) -> Result<(), Fault> {
        // Before it is confirmed the agent can still report the previous one.
        if (self.ready() || self.in_turn()) && *mode != *self.mode {
            return Err(Fault::Mode);
        }
        Ok(())
    }

    fn updated(&mut self, update: &Value, events: &mut Vec<AgentEvent>) -> Result<(), Fault> {
        let kind = text(update, "sessionUpdate")?;
        match kind {
            "user_message_chunk"
            | "available_commands_update"
            | "session_info_update"
            | "usage_update" => return Ok(()),
            "current_mode_update" => return self.keeps_mode(&update["currentModeId"]),
            "config_option_update" => {
                let options = update["configOptions"].as_array().ok_or(Fault::Message)?;
                return options
                    .iter()
                    .filter(|o| o["category"] == "mode")
                    .try_for_each(|o| self.keeps_mode(&o["currentValue"]));
            }
            "agent_message_chunk"
            | "agent_thought_chunk"
            | "tool_call"
            | "tool_call_update"
            | "plan" => {}
            _ => return Err(Fault::Message),
        }
        // Between turns there is nowhere to keep it.
        if !self.in_turn() {
            return Ok(());
        }
        match kind {
            "agent_message_chunk" => {
                let text = block(&update["content"])?;
                let id = update["messageId"].as_str();
                if self
                    .turn
                    .message
                    .as_ref()
                    .is_none_or(|m| m.1.as_deref() != id)
                {
                    self.pause(events);
                    self.turn.items += 1;
                    let item = format!("message-{}", self.turn.items);
                    events.push(AgentEvent::Open {
                        item: item.clone(),
                        kind: ItemKind::AgentMessage,
                        of: None,
                    });
                    self.turn.message = Some((item, id.map(str::to_owned)));
                }
                if let Some((item, _)) = &self.turn.message {
                    let item = item.clone();
                    events.push(AgentEvent::Text { item, text });
                }
            }
            // It can be private reasoning. Only its place is kept.
            "agent_thought_chunk" => {
                if !self.turn.thinking {
                    self.pause(events);
                    let kind = ItemKind::ReasoningSummary;
                    self.whole("thought", kind, String::new(), Ending::Done, events);
                    self.turn.thinking = true;
                }
            }
            "plan" => {
                let entries = update["entries"].as_array().ok_or(Fault::Message)?;
                let mut plan = String::new();
                for entry in entries {
                    let mark = match entry["status"].as_str() {
                        Some("completed") => 'x',
                        Some("in_progress") => '>',
                        _ => ' ',
                    };
                    plan.push_str(&format!("[{mark}] {}\n", text(entry, "content")?));
                }
                self.pause(events);
                self.whole("plan", ItemKind::Plan, plan, Ending::Done, events);
            }
            _ => self.tool(update, events)?,
        }
        Ok(())
    }

    fn tool(&mut self, update: &Value, events: &mut Vec<AgentEvent>) -> Result<(), Fault> {
        let id = text(update, "toolCallId")?;
        let (item, result) = (format!("tool:{id}"), format!("result:{id}"));
        if id.is_empty() || result.len() > MAX_ITEM_NAME {
            return Err(Fault::Message);
        }
        if !self.turn.tools.contains_key(id) {
            self.pause(events);
            events.push(AgentEvent::Open {
                item: item.clone(),
                kind: ItemKind::ToolCall,
                of: None,
            });
            let new = Tool {
                title: String::new(),
                output: String::new(),
            };
            self.turn.tools.insert(id.into(), Some(new));
        }
        let Some(Some(tool)) = self.turn.tools.get_mut(id) else {
            return Ok(()); // Already finished.
        };
        if let Some(title) = update["title"].as_str()
            && title != tool.title
        {
            // Text is never replaced, so a better title goes below.
            let line = if tool.title.is_empty() { "" } else { "\n" };
            let text = format!("{line}{title}");
            let item = item.clone();
            events.push(AgentEvent::Text { item, text });
            tool.title = title.into();
        }
        if let Some(content) = update["content"].as_array() {
            tool.output = tool_output(content)?;
        }
        let ending = match update["status"].as_str() {
            Some("completed") => Ending::Done,
            Some("failed") => Ending::Failed,
            Some("pending" | "in_progress") | None => {
                let waiting = |(id, tool): (&String, &Option<Tool>)| {
                    id.len()
                        + tool
                            .as_ref()
                            .map_or(0, |t| 128 + t.title.len() + t.output.len())
                };
                if self.turn.tools.iter().map(waiting).sum::<usize>() > MAX_WAITING {
                    return Err(Fault::TooLarge);
                }
                return Ok(());
            }
            Some(_) => return Err(Fault::Message),
        };
        let text = std::mem::take(&mut tool.output);
        self.turn.tools.insert(id.into(), None);
        if !text.is_empty() {
            events.push(AgentEvent::Open {
                item: result.clone(),
                kind: ItemKind::ToolResult,
                of: Some(item.clone()),
            });
            events.push(AgentEvent::Text {
                item: result.clone(),
                text,
            });
            events.push(AgentEvent::Close {
                item: result,
                ending,
            });
        }
        events.push(AgentEvent::Close { item, ending });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(message: Value) -> Vec<u8> {
        message.to_string().into_bytes()
    }
    fn update(kind: &str, mut fields: Value) -> Vec<u8> {
        fields["sessionUpdate"] = json!(kind);
        line(json!({"method": "session/update", "params": {"sessionId": "s", "update": fields}}))
    }
    fn result(acp: &Acp, result: Value) -> Vec<u8> {
        line(json!({"id": acp.request, "result": result}))
    }
    fn ready() -> Acp {
        let (mut acp, _) = Acp::start("/w", "ask");
        let meta = json!({"steering": {"supported": true}});
        acp.receive(&result(&acp, json!({"protocolVersion": 1, "_meta": meta})))
            .unwrap();
        let modes = json!({"currentModeId": "auto", "availableModes": [{"id": "ask"}]});
        let session = result(&acp, json!({"sessionId": "s", "modes": modes}));
        assert_eq!(acp.receive(&session).unwrap().send.len(), 1);
        assert_eq!(acp.prompt("early"), None);
        acp.receive(&result(&acp, json!({}))).unwrap();
        acp
    }
    fn prompted() -> Acp {
        let mut acp = ready();
        acp.prompt("go").unwrap();
        assert_eq!(acp.prompt("twice"), None);
        acp
    }

    #[test]
    fn reasoning_and_images_leave_only_their_place() {
        let mut acp = prompted();
        let secret = json!({"content": {"type": "text", "text": "private"}});
        let first = acp
            .receive(&update("agent_thought_chunk", secret.clone()))
            .unwrap();
        assert_eq!(first.events.len(), 2);
        let again = acp.receive(&update("agent_thought_chunk", secret)).unwrap();
        assert_eq!(again, Step::default());
        let image = json!({"content": {"type": "image", "data": "private"}});
        let shown = acp
            .receive(&update("agent_message_chunk", image))
            .unwrap()
            .events;
        let all = format!("{first:?}{shown:?}");
        assert!(all.contains("[image omitted]") && !all.contains("private"));
    }

    #[test]
    fn a_tool_without_an_end_is_not_done() {
        let mut acp = prompted();
        let call = json!({"toolCallId": "a", "title": "Terminal"});
        acp.receive(&update("tool_call", call)).unwrap();
        let better = json!({"toolCallId": "a", "title": "ls", "status": "in_progress"});
        let step = acp.receive(&update("tool_call_update", better)).unwrap();
        assert!(matches!(&step.events[..], [AgentEvent::Text { text, .. }] if text == "\nls"));
        let end = acp
            .receive(&result(&acp, json!({"stopReason": "end_turn"})))
            .unwrap();
        assert_eq!(
            end.events,
            [
                AgentEvent::Close {
                    item: "tool:a".into(),
                    ending: Ending::Failed
                },
                AgentEvent::EndTurn(Ending::Done)
            ]
        );
        assert!(acp.prompt("next").is_some());
    }

    #[test]
    fn a_cancellation_that_nobody_asked_for_is_a_failure() {
        let mut acp = prompted();
        let stop = result(&acp, json!({"stopReason": "cancelled"}));
        let events = acp.receive(&stop).unwrap().events;
        assert_eq!(events.last(), Some(&AgentEvent::EndTurn(Ending::Failed)));
        let mut acp = prompted();
        assert!(acp.cancel().is_some());
        assert_eq!(acp.cancel(), None);
        // The agent can finish first.
        let stop = result(&acp, json!({"stopReason": "end_turn"}));
        let events = acp.receive(&stop).unwrap().events;
        assert_eq!(events, [AgentEvent::EndTurn(Ending::Done)]);
    }

    #[test]
    fn a_permission_is_never_granted() {
        let ask = |options: Value| {
            let params =
                json!({"sessionId": "s", "toolCall": {"toolCallId": "a"}, "options": options});
            line(json!({"id": "x", "method": "session/request_permission", "params": params}))
        };
        let both = json!([{"optionId": "y", "kind": "allow_always"}, {"optionId": "n", "kind": "reject_once"}]);
        let allow = json!([{"optionId": "y", "kind": "allow_once"}]);
        let sent = |acp: &mut Acp, options: &Value| {
            acp.receive(&ask(options.clone())).unwrap().send.remove(0)
        };
        assert!(sent(&mut prompted(), &both).contains(r#""optionId":"n""#));
        assert!(sent(&mut prompted(), &allow).contains(r#""outcome":"cancelled""#));
        assert!(sent(&mut ready(), &both).contains(r#""outcome":"cancelled""#));
        let mut stopping = prompted();
        stopping.cancel();
        assert!(sent(&mut stopping, &both).contains(r#""outcome":"cancelled""#));
    }

    #[test]
    fn only_extensions_are_ignored() {
        let mut acp = prompted();
        let note = line(json!({"method": "_vendor/note", "params": {}}));
        assert_eq!(acp.receive(&note).unwrap(), Step::default());
        let ask = line(json!({"id": 1, "method": "_vendor/ask"}));
        assert!(acp.receive(&ask).unwrap().send[0].contains("-32601"));
        for bad in [
            line(json!({"method": "session/other"})),
            line(json!({"id": 99, "result": {"stopReason": "end_turn"}})),
            line(json!({"id": null, "method": "fs/read_text_file"})),
            line(json!([])),
            line(
                json!({"method": "session/update", "params": {"sessionId": "other",
                "update": {"sessionUpdate": "usage_update"}}}),
            ),
            update(
                "tool_call",
                json!({"toolCallId": "a", "status": "exploded"}),
            ),
            update("tool_call", json!({"toolCallId": "a".repeat(300)})),
            result(&acp, json!({"stopReason": "bored"})),
        ] {
            assert_eq!(prompted().receive(&bad), Err(Fault::Message));
        }
        let mode = json!({"configOptions": [{"category": "mode", "currentValue": "auto"}]});
        let changed = prompted().receive(&update("config_option_update", mode));
        assert_eq!(changed, Err(Fault::Mode));
    }

    #[test]
    fn a_correction_ends_as_the_agent_says_and_never_starts_a_turn() {
        assert_eq!(ready().steer("s", "x"), None);
        let mut plain = prompted();
        plain.steering = false;
        assert_eq!(plain.steer("s", "x"), None);
        let closed = |ending| AgentEvent::Close {
            item: "s".into(),
            ending,
        };
        let send = |acp: &mut Acp, item| {
            let sent = acp.steer(item, "left").unwrap();
            assert!(sent.contains("promptRequired") && sent.contains("left"));
            serde_json::from_str::<Value>(&sent).unwrap()["id"].clone()
        };
        for (answer, ending) in [
            (json!({"result": {"outcome": "injected"}}), Ending::Done),
            (
                json!({"result": {"outcome": "promptRequired"}}),
                Ending::Failed,
            ),
            (
                json!({"error": {"code": -32000, "message": "SECRET"}}),
                Ending::Failed,
            ),
        ] {
            let mut acp = prompted();
            let mut answer = answer;
            answer["id"] = send(&mut acp, "s");
            let step = acp.receive(&line(answer.clone())).unwrap();
            assert_eq!(step.events, [closed(ending)]);
            // Only once, and the turn goes on.
            assert_eq!(acp.receive(&line(answer)), Err(Fault::Message));
        }
        let mut acp = prompted();
        let id = send(&mut acp, "s");
        let other = json!({"id": id, "result": {"outcome": "startedNewTurn"}});
        assert_eq!(acp.receive(&line(other)), Err(Fault::Message));
        // The turn ends before the answer.
        let mut acp = prompted();
        let id = send(&mut acp, "s");
        let end = result(&acp, json!({"stopReason": "end_turn"}));
        let events = acp.receive(&end).unwrap().events;
        assert_eq!(
            events,
            [closed(Ending::Failed), AgentEvent::EndTurn(Ending::Done)]
        );
        assert!(acp.prompt("next").is_some());
        let late = line(json!({"id": id, "result": {"outcome": "injected"}}));
        assert_eq!(acp.receive(&late).unwrap(), Step::default());
        // Also when it ends with an error.
        let mut acp = prompted();
        let id = send(&mut acp, "s");
        let error = line(json!({"id": acp.request, "error": {"code": -1}}));
        acp.receive(&error).unwrap();
        let late = line(json!({"id": id, "result": {"outcome": "injected"}}));
        assert_eq!(acp.receive(&late).unwrap(), Step::default());
        // After asking for the end there is nothing to correct.
        acp.prompt("next").unwrap();
        acp.cancel().unwrap();
        assert_eq!(acp.steer("s", "x"), None);
    }

    #[test]
    fn tool_output_waiting_in_memory_has_a_limit() {
        let mut acp = prompted();
        let big = "x".repeat(7 * 1024 * 1024);
        let call = |id: usize| {
            let content = json!([{"type": "content", "content": {"type": "text", "text": big}}]);
            update(
                "tool_call",
                json!({"toolCallId": id.to_string(), "content": content}),
            )
        };
        (0..4).for_each(|id| assert!(acp.receive(&call(id)).is_ok()));
        assert_eq!(acp.receive(&call(4)), Err(Fault::TooLarge));
    }
}
