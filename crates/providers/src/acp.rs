//! Agent Client Protocol v1 as Poimen speaks it. This file only translates
//! lines. Whoever owns the process moves them and stops the agent on a fault.
use poimen_domain::thread::{
    AgentEvent, Ask, Choice, ChoiceKind, Ending, ItemKind, MAX_ITEM_NAME, Usage,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

mod prompt;
pub use prompt::{PromptError, PromptFile};

pub const PROTOCOL_VERSION: u64 = 1;
/// Tool output that waits for its tools to finish, in one turn.
const MAX_WAITING: usize = 32 * 1024 * 1024;
/// Requests without an answer at the same time.
const MAX_ASKED: usize = 32;
// The parts of a request, as JSON. Together they fit one frame of a client.
// Options are never cut: nobody can choose what they cannot read.
const MAX_OPTIONS: usize = 16 * 1024;
const MAX_DETAIL: usize = 32 * 1024;
const MAX_TITLE: usize = 1024;
/// A whole question. Like options, it is never cut.
const MAX_QUESTION: usize = 48 * 1024;
/// The oldest version of each adapter that was tried with Poimen, and its command.
const TRIED: [(&str, &str, [u64; 3]); 2] = [
    (
        "@agentclientprotocol/claude-agent-acp",
        "claude-agent-acp 0.119.2",
        [0, 119, 2],
    ),
    (
        "@agentclientprotocol/codex-acp",
        "codex-acp 2.18.0",
        [2, 18, 0],
    ),
];
/// ACP's error for an agent without an account or a key.
const AUTH_REQUIRED: i64 = -32000;
const SIGN_IN: &str = "The agent has no account to work with. Sign in with its own command or give it an API key, and send the message again.";

/// The agent cannot be used any more. These texts are fixed because the words
/// of an agent can contain credentials.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    Version,
    /// Older than this one, which is the first that was tried.
    Old(&'static str),
    SignIn,
    Model,
    Mode,
    Message,
    TooLarge,
    /// It answered a request before the first prompt with this error.
    Refused(i64),
    Ended,
    /// It ended when it already had the message.
    Lost,
}

impl Fault {
    pub fn code(self) -> &'static str {
        match self {
            Self::Version | Self::Old(_) => "agent_version",
            Self::SignIn => "agent_sign_in",
            Self::Model => "agent_model",
            Self::Mode => "agent_mode",
            Self::Message => "agent_message",
            Self::TooLarge => "agent_message_too_large",
            Self::Refused(_) => "agent_refused",
            Self::Ended | Self::Lost => "agent_ended",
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
            Self::Old(tried) => {
                return write!(f, "This agent is too old. Install {tried} or later.");
            }
            Self::SignIn => SIGN_IN,
            Self::Model => "The adapter did not offer or confirm the selected model.",
            Self::Mode => "The agent did not confirm or did not keep its permission mode.",
            Self::Message => "The agent sent a message that Poimen does not understand.",
            Self::TooLarge => "The agent sent more than Poimen accepts.",
            Self::Refused(code) => {
                return write!(f, "The agent refused to start with error {code}.");
            }
            Self::Ended => "The agent ended before its turn.",
            Self::Lost => {
                "The agent ended during its turn. Check what it did before you send the message again."
            }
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

/// A note from Poimen in the turn that is starting.
pub fn notice(text: &str) -> Vec<AgentEvent> {
    let item = || "notice".to_string();
    vec![
        AgentEvent::Open {
            item: item(),
            kind: ItemKind::Notice,
            of: None,
        },
        AgentEvent::Text {
            item: item(),
            text: text.into(),
        },
        AgentEvent::Close {
            item: item(),
            ending: Ending::Done,
        },
    ]
}

/// What one line of the agent means.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Step {
    pub events: Vec<AgentEvent>,
    /// Lines for the agent, without the line break.
    pub send: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Phase {
    Initialize,
    NewSession,
    /// Waiting for `session/resume` or `session/fork`.
    Continue,
    SetModel,
    SetMode,
    Ready,
    Prompt {
        cancelled: bool,
    },
}

#[derive(Clone, Serialize, Deserialize)]
struct Tool {
    title: String,
    output: String,
}

/// What was opened in the current turn.
#[derive(Clone, Default, Serialize, Deserialize)]
struct Turn {
    /// Numbers the items to which the agent gives no name.
    items: u64,
    message: Option<(String, Option<String>)>,
    thinking: bool,
    /// `None` when the tool has finished.
    tools: BTreeMap<String, Option<Tool>>,
    /// The user accepted something that can change the mode.
    #[serde(default)]
    switching: bool,
    /// The user rejected something, and some agents end the turn then.
    #[serde(default)]
    rejected: bool,
}

#[derive(Clone, Serialize, Deserialize)]
struct Asked {
    id: Value,
    question: bool,
    /// The options that accept it.
    #[serde(default)]
    accepts: Vec<String>,
    /// Accepting it can change the mode, as with a plan.
    #[serde(default)]
    switches: bool,
}

impl Asked {
    fn reply(&self, answer: Value) -> String {
        json!({"jsonrpc": "2.0", "id": self.id, "result": answer}).to_string()
    }

    fn cancelled(&self) -> String {
        self.reply(if self.question {
            json!({"action": "cancel"})
        } else {
            outcome(None)
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum NativeBilling {
    CodexSubscription,
    CodexApi,
    ClaudeApi,
    ClaudeCloud,
}

impl NativeBilling {
    fn label(self) -> &'static str {
        match self {
            Self::CodexSubscription => "Codex subscription",
            Self::CodexApi => "OpenAI API",
            Self::ClaudeApi => "Claude API",
            Self::ClaudeCloud => "Claude cloud",
        }
    }
}

/// One connection with one session. Another process can go on with a copy.
#[derive(Clone, Serialize, Deserialize)]
pub struct Acp {
    #[serde(default)]
    billing: Option<NativeBilling>,
    #[serde(default)]
    billing_confirmed: bool,
    #[serde(default)]
    pinned_model: Option<String>,
    #[serde(default)]
    reviewed_ceiling: Option<String>,
    #[serde(default)]
    deny_tool_requests: bool,
    cwd: String,
    mode: String,
    /// The mode for the next turn, chosen while the agent was changing to `mode`.
    #[serde(default)]
    next_mode: Option<String>,
    /// All of its modes. One saved by an older daemon does not have them.
    #[serde(default)]
    modes: Vec<String>,
    /// Those that the user can choose for this conversation.
    #[serde(default)]
    allowed: Vec<String>,
    session: String,
    phase: Phase,
    /// The request that moves the phase. There is never more than one waiting.
    request: u64,
    /// The number of the last request of any kind.
    last: u64,
    turn: Turn,
    /// Whether the agent takes corrections in the middle of a turn.
    steering: bool,
    #[serde(default)]
    attachments: prompt::Capabilities,
    /// Corrections without an answer. `None` once their turn is over.
    steers: BTreeMap<u64, Option<String>>,
    /// Requests that wait for the user: their item and the ID that the agent
    /// gave them.
    asked: BTreeMap<String, Asked>,
    /// The account the agent says it works with, as it names it.
    #[serde(default)]
    account: Option<String>,
    /// When a usage limit that the provider reported in this turn ends (P69).
    #[serde(default)]
    limit_resets_ms: Option<i64>,
    /// The session to go on with, if any (P66).
    #[serde(default)]
    origin: Origin,
    /// The agent declared the capability and confirmed it: it has the context
    /// of `origin`.
    #[serde(default)]
    continued: bool,
    /// The agent will read a summary unless it has that context.
    #[serde(default)]
    summarised: bool,
    /// The user was told that the agent starts without that context.
    #[serde(default)]
    told: bool,
}

/// Where a process of the agent starts its conversation.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    #[default]
    New,
    /// The provider session of an earlier process of this thread.
    Resume(String),
    /// A provider session to copy into a new one.
    Fork(String),
}

const LIMITED: &str = "The account of the agent reached its usage limit.";

/// Milliseconds since 1970 of `YYYY-MM-DDTHH:MM:SS[.fff]Z`. Anything else: `None`.
pub fn iso_ms(text: &str) -> Option<i64> {
    let b = text.as_bytes();
    let shape = [(4, b'-'), (7, b'-'), (10, b'T'), (13, b':'), (16, b':')];
    if b.len() < 20 || !text.ends_with('Z') || shape.iter().any(|&(i, c)| b[i] != c) {
        return None;
    }
    let n = |r: std::ops::Range<usize>| text.get(r)?.parse::<i64>().ok();
    let (y, m, d) = (n(0..4)?, n(5..7)?, n(8..10)?);
    let (h, min, s) = (n(11..13)?, n(14..16)?, n(17..19)?);
    let millis = match &text[19..text.len() - 1] {
        "" => 0,
        f if f.len() > 1 && f.len() <= 10 && f.starts_with('.') => {
            let digits = &f[1..f.len().min(4)];
            digits.parse::<i64>().ok()? * 10i64.pow(3 - digits.len() as u32)
        }
        _ => return None,
    };
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || h > 23 || min > 59 || s > 60 {
        return None;
    }
    // Days from 1970-01-01 of a civil date (Howard Hinnant's algorithm).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
    Some(((days * 24 + h) * 60 + min) * 60_000 + s * 1000 + millis)
}

/// Told when an agent could not go on with its earlier session.
pub const NOT_CONTINUED: &str = "The agent could not go on with its earlier session. \
    It gets a summary of the conversation instead, so its context is not the same.";

fn request(id: u64, method: &str, params: Value) -> String {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string()
}

fn outcome(option: Option<&Value>) -> Value {
    match option {
        Some(id) => json!({"outcome": {"outcome": "selected", "optionId": id}}),
        None => json!({"outcome": {"outcome": "cancelled"}}),
    }
}

/// The beginning and the end of a text that takes more than `max` as JSON, and
/// how many bytes are missing.
fn shorten(text: String, max: usize) -> (String, u64) {
    let size = |text: &str| json!(text).to_string().len();
    if size(&text) <= max {
        return (text, 0);
    }
    let mut half = max / 2;
    loop {
        half /= 2;
        let head = text.floor_char_boundary(half);
        let tail = text.ceil_char_boundary(text.len().saturating_sub(half));
        let (head, omitted, tail) = (&text[..head], tail - head, &text[tail..]);
        let short = format!("{head}\n[{omitted} bytes omitted]\n{tail}");
        if size(&short) <= max {
            return (short, omitted as u64);
        }
    }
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
        // Only a place on the screen of a client.
        "terminal" => Ok(String::new()),
        _ => Err(Fault::Message),
    });
    Ok(parts.collect::<Result<Vec<_>, _>>()?.join("\n"))
}

/// Everything that the agent says about a tool before it runs.
fn detail(tool: &Value) -> Result<String, Fault> {
    let mut parts = vec![];
    for part in tool["content"].as_array().into_iter().flatten() {
        if part["type"] != "diff" {
            parts.push(tool_output(std::slice::from_ref(part))?);
            continue;
        }
        let mut diff = text(part, "path")?.to_string();
        for (sign, text) in [
            ('-', part["oldText"].as_str().unwrap_or_default()),
            ('+', text(part, "newText")?),
        ] {
            text.lines().for_each(|l| diff += &format!("\n{sign}{l}"));
        }
        parts.push(diff);
    }
    if let Some(input) = tool.get("rawInput").filter(|i| !i.is_null()) {
        parts.push(serde_json::to_string_pretty(input).map_err(|_| Fault::Message)?);
    }
    Ok(parts.join("\n"))
}

/// The context window and the session cost of an `usage_update`.
fn context_usage(update: &Value, account: &Option<String>) -> Usage {
    let cost = &update["cost"];
    let short = |v: &Value| {
        v.as_str()
            .filter(|t| !t.is_empty() && t.len() <= MAX_ITEM_NAME)
            .map(str::to_owned)
    };
    Usage {
        account: account.clone(),
        model: short(&update["_meta"]["_claude/model"]),
        context_used: update["used"].as_u64(),
        context_size: update["size"].as_u64(),
        // The number as the agent wrote it, so that nothing is rounded.
        session_cost: cost["amount"]
            .as_number()
            .filter(|n| n.as_f64().is_some_and(|f| f >= 0.0))
            .map(|n| n.to_string()),
        currency: short(&cost["currency"]),
        ..Usage::default()
    }
}

/// The version to install instead, if this is an older one. Others are not known.
fn old(agent: &Value) -> Option<&'static str> {
    let (_, tried, first) = TRIED.iter().find(|t| agent["name"] == t.0)?;
    let version = agent["version"].as_str().unwrap_or_default();
    let numbers = version.split(['-', '+']).next().unwrap_or_default();
    let numbers: Option<Vec<u64>> = numbers.split('.').map(|n| n.parse().ok()).collect();
    (numbers.is_none_or(|n| n[..] < first[..])).then_some(*tried)
}

fn choices(options: &Value) -> Result<Vec<Choice>, Fault> {
    let options = options.as_array().ok_or(Fault::Message)?;
    let mut out: Vec<Choice> = vec![];
    for option in options {
        let id = text(option, "optionId")?;
        let kind = serde_json::from_value(option["kind"].clone()).map_err(|_| Fault::Message)?;
        // With the same ID nobody knows which one was chosen.
        if id.is_empty() || out.iter().any(|o| o.id == id) {
            return Err(Fault::Message);
        }
        out.push(Choice {
            id: id.into(),
            name: text(option, "name")?.into(),
            kind,
        });
    }
    if json!(out).to_string().len() > MAX_OPTIONS {
        return Err(Fault::TooLarge);
    }
    Ok(out)
}

impl Acp {
    /// The first line to send. `mode` is one of the modes of the agent, and no
    /// prompt is possible until the agent confirms it.
    pub fn start(cwd: &str, mode: &str) -> (Self, String) {
        Self::start_from(cwd, mode, Origin::New)
    }

    /// Like `start`, but go on with `origin` when the agent declares and
    /// confirms that it can. Otherwise it starts a new session.
    pub fn start_from(cwd: &str, mode: &str, origin: Origin) -> (Self, String) {
        let mut acp = Self {
            billing: None,
            billing_confirmed: false,
            pinned_model: None,
            reviewed_ceiling: None,
            deny_tool_requests: false,
            cwd: cwd.into(),
            mode: mode.into(),
            next_mode: None,
            modes: vec![],
            allowed: vec![],
            session: String::new(),
            phase: Phase::Initialize,
            request: 0,
            last: 0,
            turn: Turn::default(),
            steering: false,
            attachments: Default::default(),
            steers: BTreeMap::new(),
            asked: BTreeMap::new(),
            account: None,
            limit_resets_ms: None,
            origin,
            continued: false,
            summarised: false,
            told: false,
        };
        // Neither files nor terminals are offered: the agent uses its own tools.
        // Forms are. Pages to open are not, because nobody can say that they did.
        let first = acp.ask(
            "initialize",
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "clientCapabilities": {"elicitation": {"form": {}}},
                "clientInfo": {"name": "poimen", "version": env!("CARGO_PKG_VERSION")},
            }),
        );
        (acp, first)
    }

    pub fn require_model(&mut self, model: String) -> Result<(), Fault> {
        if self.phase != Phase::Initialize || !poimen_domain::flow::model_id(&model) {
            return Err(Fault::Model);
        }
        self.pinned_model = Some(model);
        Ok(())
    }

    pub fn require_billing(&mut self, billing: NativeBilling) {
        self.billing = Some(billing);
        self.billing_confirmed = false;
    }

    /// The ceiling that was in force when this flow's adapter was launched.
    pub fn restrict_flow(&mut self, ceiling: &str, deny_tools: bool) {
        self.reviewed_ceiling = Some(ceiling.to_owned());
        self.deny_tool_requests = deny_tools;
    }

    pub fn reviewed_ceiling(&self) -> Option<&str> {
        self.reviewed_ceiling.as_deref()
    }

    /// The native modes that the operator may select.
    pub fn allow(&mut self, modes: Vec<String>) {
        self.allowed = modes;
    }

    /// The caller gives the agent a summary when it does not go on with its
    /// session. Once it is ready, the turn says so.
    pub fn summarise(&mut self) {
        self.summarised = true;
    }

    /// Whether the agent has the context of the session it was asked to go on with.
    pub fn continued(&self) -> bool {
        self.continued
    }

    /// The mode that the agent confirmed.
    pub fn mode(&self) -> Option<&str> {
        self.started().then_some(&*self.mode)
    }

    /// Use `mode` from the next turn on. The agent takes no prompt until it
    /// confirms it. During a turn this does nothing.
    pub fn set_mode(&mut self, mode: &str) -> Result<Option<String>, Fault> {
        if !self.modes.is_empty() && !self.modes.iter().any(|m| m == mode) {
            return Err(Fault::Mode);
        }
        match self.phase {
            Phase::Prompt { .. } => return Ok(None),
            Phase::SetMode => self.next_mode = Some(mode.into()),
            Phase::Ready if self.mode != mode => {
                self.mode = mode.into();
                return Ok(Some(self.ask_mode()));
            }
            _ => self.mode = mode.into(),
        }
        Ok(None)
    }

    fn ask_mode(&mut self) -> String {
        self.phase = Phase::SetMode;
        let params = json!({"sessionId": self.session, "modeId": self.mode});
        self.ask("session/set_mode", params)
    }

    pub fn ready(&self) -> bool {
        self.phase == Phase::Ready
    }

    /// Whether the agent accepted its first message or could do it.
    pub fn started(&self) -> bool {
        self.ready() || self.in_turn()
    }

    /// `None` unless the agent is ready.
    pub fn prompt(&mut self, message: &str) -> Option<String> {
        self.prompt_with_attachments(message, &[], usize::MAX).ok()
    }

    /// Ask the agent to stop its turn. The turn goes on until it answers, but
    /// what it asked cannot be approved any more.
    pub fn cancel(&mut self) -> Vec<String> {
        if self.phase != (Phase::Prompt { cancelled: false }) {
            return vec![];
        }
        self.phase = Phase::Prompt { cancelled: true };
        let params = json!({"sessionId": self.session});
        let cancel = json!({"jsonrpc": "2.0", "method": "session/cancel", "params": params});
        let asked = std::mem::take(&mut self.asked);
        std::iter::once(cancel.to_string())
            .chain(asked.values().map(Asked::cancelled))
            .collect()
    }

    /// Give the agent the ID of the option that the user chose for `item`, or
    /// the content of its form. Without any it is told that they refused.
    /// `None` when it does not wait for this answer.
    pub fn answer(&mut self, item: &str, answer: Option<&Value>) -> Option<String> {
        let asked = self.asked.remove(item)?;
        let chosen = answer.and_then(Value::as_str);
        let accepted = asked.accepts.iter().any(|id| chosen == Some(id));
        self.turn.switching |= accepted && asked.switches;
        self.turn.rejected |= !accepted && !asked.question;
        Some(asked.reply(match answer {
            Some(content) if asked.question => json!({"action": "accept", "content": content}),
            None if asked.question => json!({"action": "decline"}),
            option => outcome(option),
        }))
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
                let params = &message["params"];
                if self.phase == (Phase::Prompt { cancelled: false }) {
                    let flow_mode_switch = self.reviewed_ceiling.is_some()
                        && params["toolCall"]["kind"] == "switch_mode";
                    let (of, ask) = match method {
                        "session/request_permission"
                            if !self.deny_tool_requests && !flow_mode_switch =>
                        {
                            self.permission(params)?
                        }
                        "elicitation/create" if params["mode"] == "form" => {
                            self.question(params)?
                        }
                        _ => (None, None),
                    };
                    if let Some(ask) = ask {
                        let switches = params["toolCall"]["kind"] == "switch_mode";
                        self.wait(id, of, ask, switches, &mut step.events)?;
                        return Ok(step);
                    }
                }
                let answer = self.requested(method, params, &mut step.events)?;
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
            (Some("$/cancel_request"), None) => {
                self.withdrawn(&message["params"]["requestId"], &mut step)
            }
            // Codex: a meter at its limit, and when it ends.
            (Some("quota/status_update"), None) => {
                let pools = message["params"]["pools"].as_array().into_iter().flatten();
                let meters = pools.flat_map(|p| p["meters"].as_array().into_iter().flatten());
                let exceeded = meters.filter(|m| m["status"] == "exceeded");
                let resets = exceeded.filter_map(|m| m["resetsAt"].as_str().and_then(iso_ms));
                if let Some(at) = resets.max() {
                    self.limit_resets_ms = Some(at);
                }
            }
            (Some("_auth/status_update"), None)
                if matches!(
                    self.billing,
                    Some(NativeBilling::CodexSubscription | NativeBilling::CodexApi)
                ) =>
            {
                let kind = message["params"]["authStatus"]["kind"].as_str();
                self.billing_confirmed = matches!(
                    (self.billing, kind),
                    (Some(NativeBilling::CodexSubscription), Some("account"))
                        | (Some(NativeBilling::CodexApi), Some("api_key"))
                );
                if self.in_turn() && !self.billing_confirmed {
                    return Err(Fault::SignIn);
                }
            }
            (Some("auth/status_update"), None) => {
                let accounts = message["params"]["accounts"].as_array();
                let active = accounts.into_iter().flatten().find(|a| a["active"] == true);
                if let Some(billing) = self.billing {
                    let status = &message["params"];
                    match billing {
                        NativeBilling::ClaudeApi | NativeBilling::ClaudeCloud => {
                            self.billing_confirmed = claude_api_authenticated(
                                status,
                                billing == NativeBilling::ClaudeCloud,
                            );
                        }
                        _ if status["state"] != "authenticated" => self.billing_confirmed = false,
                        _ => {}
                    }
                    if self.in_turn() && !self.billing_confirmed {
                        return Err(Fault::SignIn);
                    }
                    self.account = self.billing_confirmed.then(|| billing.label().to_owned());
                } else {
                    self.account = active
                        .and_then(|a| a["label"].as_str())
                        .filter(|l| !l.is_empty() && l.len() <= MAX_ITEM_NAME)
                        .map(str::to_owned);
                }
            }
            // Nobody waits for an answer to any other notification.
            (Some(_), None) => {}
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
            (Phase::SetModel, Some(_)) => return Err(Fault::Model),
            (Phase::SetModel, None) => {
                let option = model_option(&result["configOptions"])?;
                if option["currentValue"].as_str() != self.pinned_model.as_deref() {
                    return Err(Fault::Model);
                }
                step.send.push(self.ask_mode());
            }
            // The session is gone or cannot be copied: start a new one.
            (Phase::Continue, Some(code)) if code != AUTH_REQUIRED => {
                return self.new_session(step);
            }
            (Phase::Prompt { .. }, Some(code)) => {
                self.phase = Phase::Ready;
                self.asked.clear();
                self.steers.values_mut().for_each(|item| *item = None);
                // A limit is confirmed by the kind of the error (Claude) or by a
                // meter at its limit in this turn (Codex), never by its words.
                let resets = self.limit_resets_ms.take();
                let kind = &message["error"]["data"]["errorKind"];
                let limited = *kind == "rate_limit" || resets.is_some();
                if limited {
                    step.events.push(AgentEvent::Limit {
                        resets_at_ms: resets,
                    });
                }
                step.events.extend(match code {
                    AUTH_REQUIRED => failure(SIGN_IN),
                    _ if limited => failure(LIMITED),
                    _ => failure(&format!("The agent answered with error {code}.")),
                });
            }
            (_, Some(AUTH_REQUIRED)) => return Err(Fault::SignIn),
            (_, Some(code)) => return Err(Fault::Refused(code)),
            (Phase::Initialize, None) => {
                if result["protocolVersion"].as_u64() != Some(PROTOCOL_VERSION) {
                    return Err(Fault::Version);
                }
                if let Some(tried) = old(&result["agentInfo"]) {
                    return Err(Fault::Old(tried));
                }
                let caps = &result["agentCapabilities"]["promptCapabilities"];
                self.attachments = prompt::Capabilities {
                    image: caps["image"] == true,
                    embedded: caps["embeddedContext"] == true,
                };
                self.steering = result["_meta"]["steering"]["supported"] == true;
                let can = &result["agentCapabilities"]["sessionCapabilities"];
                let (method, session) = match &self.origin {
                    Origin::Resume(id) if can["resume"].is_object() => ("session/resume", id),
                    Origin::Fork(id) if can["fork"].is_object() => ("session/fork", id),
                    _ => return self.new_session(step),
                };
                self.phase = Phase::Continue;
                let params = json!({"sessionId": session, "cwd": self.cwd, "mcpServers": []});
                step.send.push(self.ask(method, params));
            }
            (Phase::Continue, None) => {
                // A resumed session keeps its ID; a fork gets a new one.
                let session = match (&self.origin, result["sessionId"].as_str()) {
                    (Origin::Fork(_), Some(id)) => id.to_string(),
                    (Origin::Resume(id), _) => id.clone(),
                    _ => return Err(Fault::Message),
                };
                self.continued = true;
                self.opened(&session, result, step)?;
            }
            (Phase::NewSession, None) => {
                let session = text(result, "sessionId")?.to_string();
                self.opened(&session, result, step)?;
            }
            (Phase::SetMode, None) if message.get("result").is_some() => {
                self.phase = Phase::Ready;
                if self.summarised && !self.continued && !self.told {
                    self.told = true;
                    step.events.extend(notice(NOT_CONTINUED));
                }
                if let Some(next) = self.next_mode.take() {
                    step.send.extend(self.set_mode(&next)?);
                }
            }
            (Phase::Prompt { cancelled }, None) => {
                self.phase = Phase::Ready;
                let tokens = &result["usage"];
                if tokens.is_object() {
                    let count = |key: &str| tokens[key].as_u64();
                    step.events.push(AgentEvent::Usage(Usage {
                        account: self.account.clone(),
                        input_tokens: count("inputTokens"),
                        output_tokens: count("outputTokens"),
                        cached_read_tokens: count("cachedReadTokens"),
                        cached_write_tokens: count("cachedWriteTokens"),
                        thought_tokens: count("thoughtTokens"),
                        total_tokens: count("totalTokens"),
                        ..Usage::default()
                    }));
                }
                self.finish(text(result, "stopReason")?, cancelled, &mut step.events)?;
            }
            _ => return Err(Fault::Message),
        }
        Ok(())
    }

    fn new_session(&mut self, step: &mut Step) -> Result<(), Fault> {
        self.phase = Phase::NewSession;
        let params = json!({"cwd": self.cwd, "mcpServers": []});
        step.send.push(self.ask("session/new", params));
        Ok(())
    }

    /// The answer that names the session and its modes.
    fn opened(&mut self, session: &str, result: &Value, step: &mut Step) -> Result<(), Fault> {
        if session.is_empty() || session.len() > MAX_ITEM_NAME {
            return Err(Fault::Message);
        }
        self.session = session.into();
        let modes = result["modes"]["availableModes"].as_array();
        self.modes = modes
            .into_iter()
            .flatten()
            .filter_map(|m| m["id"].as_str().map(str::to_owned))
            .collect();
        if !self.modes.contains(&self.mode) {
            return Err(Fault::Mode);
        }
        step.events
            .push(AgentEvent::ProviderSession(session.into()));
        if let Some(model) = &self.pinned_model {
            let option = model_option(&result["configOptions"])?;
            if option["currentValue"] != model.as_str() {
                let choices = option["options"].as_array().ok_or(Fault::Model)?;
                let offered = |o: &Value| o["value"] == model.as_str();
                if !choices.iter().any(|o| {
                    offered(o)
                        || o["options"]
                            .as_array()
                            .is_some_and(|group| group.iter().any(offered))
                }) {
                    return Err(Fault::Model);
                }
                let id = option["id"]
                    .as_str()
                    .filter(|s| s.len() <= MAX_ITEM_NAME && !s.is_empty())
                    .ok_or(Fault::Model)?;
                self.phase = Phase::SetModel;
                let params = json!({"sessionId":session,"configId":id,"value":model});
                step.send
                    .push(self.ask("session/set_config_option", params));
                return Ok(());
            }
        }
        step.send.push(self.ask_mode());
        Ok(())
    }

    fn finish(
        &mut self,
        reason: &str,
        cancelled: bool,
        events: &mut Vec<AgentEvent>,
    ) -> Result<(), Fault> {
        // The end of the turn closes them. A late answer changes nothing.
        self.asked.clear();
        let steers: Vec<_> = self.steers.values_mut().filter_map(Option::take).collect();
        let failed = match reason {
            "end_turn" => None,
            "cancelled" if cancelled || self.turn.rejected => {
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

    pub fn in_turn(&self) -> bool {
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
        let question = method == "elicitation/create";
        if !permission
            && !question
            && !method.starts_with("fs/")
            && !method.starts_with("terminal/")
        {
            return Err(Fault::Message);
        }
        // A question can be about the start, before there is a session.
        if !question || params["sessionId"].is_string() {
            self.in_session(params)?;
        }
        if self.in_turn() {
            self.pause(events);
            let title = params["toolCall"]["title"].as_str();
            let title = title.or(params["message"].as_str());
            let text = title.filter(|_| permission || question).unwrap_or(method);
            self.whole(
                "request",
                ItemKind::Request,
                text.into(),
                Ending::Failed,
                events,
            );
        }
        // Without a turn that goes on there is nobody to ask.
        Ok(match (permission, question) {
            (true, _) => Some(outcome(None)),
            (_, true) => Some(json!({"action": "cancel"})),
            _ => None,
        })
    }

    /// Keep a request for the user. The agent waits until `answer` or `cancel`.
    fn wait(
        &mut self,
        id: &Value,
        of: Option<String>,
        ask: Ask,
        switches: bool,
        events: &mut Vec<AgentEvent>,
    ) -> Result<(), Fault> {
        if self.asked.values().any(|old| old.id == *id) {
            return Err(Fault::Message);
        }
        if self.asked.len() == MAX_ASKED {
            return Err(Fault::TooLarge);
        }
        self.pause(events);
        self.turn.items += 1;
        let item = format!("ask-{}", self.turn.items);
        let question = matches!(ask, Ask::Question { .. });
        let accepts = match &ask {
            Ask::Permission { options, .. } => options
                .iter()
                .filter(|o| matches!(o.kind, ChoiceKind::AllowOnce | ChoiceKind::AllowAlways))
                .map(|o| o.id.clone())
                .collect(),
            Ask::Question { .. } => vec![],
        };
        let id = id.clone();
        let asked = Asked {
            id,
            question,
            accepts,
            switches,
        };
        self.asked.insert(item.clone(), asked);
        events.push(AgentEvent::Ask { item, of, ask });
        Ok(())
    }

    fn call(&self, id: &Value) -> Option<String> {
        let id = id.as_str()?;
        let known = self.turn.tools.contains_key(id);
        known.then(|| format!("tool:{id}"))
    }

    fn question(&self, params: &Value) -> Result<(Option<String>, Option<Ask>), Fault> {
        self.in_session(params)?;
        let schema = &params["requestedSchema"];
        if !schema["properties"].is_object() {
            return Err(Fault::Message);
        }
        let ask = Ask::Question {
            message: text(params, "message")?.into(),
            schema: schema.clone(),
        };
        if json!(ask).to_string().len() > MAX_QUESTION {
            return Err(Fault::TooLarge);
        }
        Ok((self.call(&params["toolCallId"]), Some(ask)))
    }

    fn permission(&self, params: &Value) -> Result<(Option<String>, Option<Ask>), Fault> {
        self.in_session(params)?;
        let mut options = choices(&params["options"])?;
        if self.reviewed_ceiling.is_some() {
            options.retain(|choice| choice.kind != ChoiceKind::AllowAlways);
            if options.is_empty() {
                return Ok((None, None));
            }
        }
        let tool = &params["toolCall"];
        let call = text(tool, "toolCallId")?;
        let known = self.turn.tools.get(call);
        let title = tool["title"].as_str().filter(|t| !t.is_empty());
        let title = title
            .or(known
                .and_then(Option::as_ref)
                .map(|t| &*t.title)
                .filter(|t| !t.is_empty()))
            .unwrap_or("tool");
        let of = self.call(&tool["toolCallId"]);
        let mut detail = detail(tool)?;
        // The title can be the whole command.
        let short = &title[..title.floor_char_boundary(MAX_TITLE)];
        if short != title {
            detail = format!("{title}\n{detail}");
        }
        let (detail, omitted) = shorten(detail, MAX_DETAIL);
        let ask = Ask::Permission {
            title: short.into(),
            detail,
            omitted,
            options,
        };
        Ok((of, Some(ask)))
    }

    /// The agent does not need the answer any more.
    fn withdrawn(&mut self, id: &Value, step: &mut Step) {
        let Some(item) = self
            .asked
            .iter()
            .find_map(|(item, old)| (old.id == *id).then(|| item.clone()))
        else {
            return;
        };
        self.asked.remove(&item);
        let error = json!({"code": -32800, "message": "Request cancelled"});
        let reply = json!({"jsonrpc": "2.0", "id": id, "error": error});
        step.send.push(reply.to_string());
        let ending = Ending::Cancelled;
        step.events.push(AgentEvent::Close { item, ending });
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

    fn keeps_mode(&mut self, mode: &Value) -> Result<(), Fault> {
        // Before it is confirmed the agent can still report the previous one.
        if !(self.ready() || self.in_turn()) || *mode == *self.mode {
            return Ok(());
        }
        match self.allowed.iter().find(|m| *mode == ***m) {
            Some(mode) if self.in_turn() && self.turn.switching => self.mode = mode.clone(),
            _ => return Err(Fault::Mode),
        }
        self.turn.switching = false;
        Ok(())
    }

    fn updated(&mut self, update: &Value, events: &mut Vec<AgentEvent>) -> Result<(), Fault> {
        let kind = text(update, "sessionUpdate")?;
        match kind {
            "user_message_chunk" | "available_commands_update" | "session_info_update" => {
                return Ok(());
            }
            "usage_update" => {
                // Claude with an account that has limits: its state and when it ends.
                let limit = &update["_meta"]["_claude/rateLimit"];
                if limit["status"] == "rejected"
                    && let Some(at) = limit["resetsAt"].as_i64()
                {
                    self.limit_resets_ms = Some(at.saturating_mul(1000));
                }
                // Only a turn has somewhere to keep it.
                if self.in_turn() {
                    events.push(AgentEvent::Usage(context_usage(update, &self.account)));
                }
                return Ok(());
            }
            "current_mode_update" => return self.keeps_mode(&update["currentModeId"]),
            "config_option_update" => {
                if let Some(model) = &self.pinned_model
                    && (self.ready() || self.in_turn() || self.phase == Phase::SetMode)
                    && model_option(&update["configOptions"])?["currentValue"] != model.as_str()
                {
                    return Err(Fault::Model);
                }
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
        if let Some(content) = update["content"].as_array()
            && content.iter().any(|c| c["type"] != "terminal")
        {
            tool.output = tool_output(content)?;
        }
        // Codex puts what a command writes here, in parts.
        if let Some(more) = update["_meta"]["terminal_output_delta"]["data"].as_str() {
            tool.output += more;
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

fn model_option(options: &Value) -> Result<&Value, Fault> {
    let mut matches = options
        .as_array()
        .ok_or(Fault::Model)?
        .iter()
        .filter(|option| {
            option["type"] == "select" && (option["category"] == "model" || option["id"] == "model")
        });
    let selected = matches.next().ok_or(Fault::Model)?;
    if matches.next().is_some() {
        return Err(Fault::Model);
    }
    Ok(selected)
}

pub fn claude_api_authenticated(status: &Value, cloud: bool) -> bool {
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
    fn a_change_of_mode_is_confirmed_before_the_next_prompt() {
        let sent = |line: &str| serde_json::from_str::<Value>(line).unwrap()["params"].clone();
        let mut acp = ready();
        acp.modes = vec!["ask".into(), "plan".into(), "write".into()];
        assert_eq!(acp.mode(), Some("ask"));
        assert_eq!(acp.set_mode("ask"), Ok(None));
        assert_eq!(acp.set_mode("unknown"), Err(Fault::Mode));
        let line = acp.set_mode("plan").unwrap().unwrap();
        assert_eq!(sent(&line)["modeId"], "plan");
        assert_eq!(acp.mode(), None);
        assert_eq!(acp.prompt("early"), None);
        // Another change before the agent confirms this one.
        assert_eq!(acp.set_mode("write"), Ok(None));
        let step = acp.receive(&result(&acp, json!({}))).unwrap();
        assert_eq!(sent(&step.send[0])["modeId"], "write");
        assert_eq!(acp.mode(), None);
        assert_eq!(acp.prompt("early"), None);
        assert_eq!(acp.receive(&result(&acp, json!({}))), Ok(Step::default()));
        assert_eq!(acp.mode(), Some("write"));
        // The turn keeps its mode, and the agent cannot go back to another one.
        acp.prompt("go").unwrap();
        assert_eq!(acp.set_mode("ask"), Ok(None));
        assert_eq!(acp.mode(), Some("write"));
        let old = update("current_mode_update", json!({"currentModeId": "plan"}));
        assert_eq!(acp.receive(&old), Err(Fault::Mode));
        // Before the session exists there is nothing to confirm.
        let (mut acp, _) = Acp::start("/w", "ask");
        assert_eq!(acp.set_mode("plan"), Ok(None));
        assert_eq!((&*acp.mode, acp.mode()), ("plan", None));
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
        assert_eq!(acp.cancel().len(), 1);
        assert!(acp.cancel().is_empty());
        // The agent can finish first.
        let stop = result(&acp, json!({"stopReason": "end_turn"}));
        let events = acp.receive(&stop).unwrap().events;
        assert_eq!(events, [AgentEvent::EndTurn(Ending::Done)]);
    }

    fn asks(id: Value, tool: Value, options: Value) -> Vec<u8> {
        let params = json!({"sessionId": "s", "toolCall": tool, "options": options});
        line(json!({"id": id, "method": "session/request_permission", "params": params}))
    }
    fn both() -> Value {
        json!([{"optionId": "y", "name": "Sí, siempre", "kind": "allow_always"},
               {"optionId": "n", "name": "No", "kind": "reject_once"}])
    }
    /// The request that the agent made and what was sent back at once.
    fn asked(acp: &mut Acp, message: &[u8]) -> (String, Ask) {
        let step = acp.receive(message).unwrap();
        assert!(step.send.is_empty(), "{step:?}");
        match step.events.last() {
            Some(AgentEvent::Ask { item, ask, .. }) => (item.clone(), ask.clone()),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn flow_tools_cannot_broaden_the_review_or_persist_an_approval() {
        let mut acp = prompted();
        acp.restrict_flow("ask", false);
        let options = json!([{"optionId":"once","name":"Allow once","kind":"allow_once"},
                             {"optionId":"persist","name":"Always allow","kind":"allow_always"}]);
        let switch = asks(
            json!(1),
            json!({"toolCallId":"c","kind":"switch_mode"}),
            options.clone(),
        );
        assert_eq!(
            serde_json::from_str::<Value>(&acp.receive(&switch).unwrap().send[0]).unwrap()["result"]
                ["outcome"]["outcome"],
            "cancelled"
        );
        let request = asks(json!(2), json!({"toolCallId":"c"}), options);
        let (_, Ask::Permission { options, .. }) = asked(&mut acp, &request) else {
            panic!("expected permission")
        };
        assert_eq!(
            options
                .iter()
                .map(|choice| choice.id.as_str())
                .collect::<Vec<_>>(),
            ["once"]
        );
    }

    #[test]
    fn a_permission_waits_and_gets_one_option_of_the_agent() {
        let mut acp = prompted();
        let call = json!({"toolCallId": "a", "title": "Edit", "status": "pending"});
        acp.receive(&update("tool_call", call)).unwrap();
        let diff = json!({"type": "diff", "path": "/w/a", "oldText": "1\n2", "newText": "3"});
        let tool = json!({"toolCallId": "a", "content": [diff], "rawInput": {"force": true}});
        let step = acp.receive(&asks(json!("x"), tool, both())).unwrap();
        let [AgentEvent::Ask { item, of, ask }] = &step.events[..] else {
            panic!("{step:?}")
        };
        assert!(step.send.is_empty());
        assert_eq!(of.as_deref(), Some("tool:a"));
        let Ask::Permission {
            title,
            detail,
            omitted,
            options,
        } = ask
        else {
            panic!()
        };
        assert_eq!((&**title, *omitted), ("Edit", 0));
        assert_eq!(detail, "/w/a\n-1\n-2\n+3\n{\n  \"force\": true\n}");
        let seen: Vec<_> = options.iter().map(|o| (&*o.id, &*o.name)).collect();
        assert_eq!(seen, [("y", "Sí, siempre"), ("n", "No")]);
        // Another one at the same time, with a number for its ID.
        let tool = json!({"toolCallId": "b"});
        let (other, _) = asked(&mut acp, &asks(json!(7), tool, both()));
        assert_eq!(acp.answer("nothing", Some(&json!("y"))), None);
        let sent: Value =
            serde_json::from_str(&acp.answer(&other, Some(&json!("n"))).unwrap()).unwrap();
        let chosen = json!({"outcome": {"outcome": "selected", "optionId": "n"}});
        assert_eq!((&sent["id"], &sent["result"]), (&json!(7), &chosen));
        assert_eq!(acp.answer(&other, Some(&json!("y"))), None);
        let sent = acp.answer(item, None).unwrap();
        assert!(sent.contains(r#""outcome":"cancelled""#) && sent.contains(r#""id":"x""#));
    }

    #[test]
    fn a_permission_without_anybody_to_ask_is_cancelled() {
        let ask = asks(json!("x"), json!({"toolCallId": "a"}), both());
        let mut stopping = prompted();
        stopping.cancel();
        for mut acp in [ready(), stopping] {
            let sent = acp.receive(&ask).unwrap().send.remove(0);
            assert!(sent.contains(r#""outcome":"cancelled""#));
        }
        // The one that was waiting is answered after the cancellation.
        let mut acp = prompted();
        let (item, _) = asked(&mut acp, &ask);
        let sent = acp.cancel();
        assert!(sent[0].contains("session/cancel"));
        assert!(sent[1].contains(r#""outcome":"cancelled""#) && sent.len() == 2);
        assert_eq!(acp.answer(&item, Some(&json!("y"))), None);
        // The agent can take it back, or end its turn without the answer.
        let mut acp = prompted();
        let (item, _) = asked(&mut acp, &ask);
        let back =
            |id: &str| line(json!({"method": "$/cancel_request", "params": {"requestId": id}}));
        assert_eq!(acp.receive(&back("other")).unwrap(), Step::default());
        let step = acp.receive(&back("x")).unwrap();
        assert!(step.send[0].contains("-32800"));
        let ending = Ending::Cancelled;
        let closed = AgentEvent::Close {
            item: item.clone(),
            ending,
        };
        assert_eq!(step.events, [closed]);
        assert_eq!(acp.answer(&item, Some(&json!("y"))), None);
        for end in [
            json!({"result": {"stopReason": "end_turn"}}),
            json!({"error": {"code": -1}}),
        ] {
            let mut acp = prompted();
            let (item, _) = asked(&mut acp, &ask);
            let mut end = end;
            end["id"] = json!(acp.request);
            acp.receive(&line(end)).unwrap();
            assert_eq!(acp.answer(&item, Some(&json!("y"))), None);
        }
    }

    #[test]
    fn a_question_waits_for_the_form_of_the_agent() {
        let ask = |params: Value| {
            line(json!({"id": 1, "method": "elicitation/create", "params": params}))
        };
        let schema = json!({"type": "object", "properties": {"a": {"type": "string"}}});
        let form = json!({"mode": "form", "sessionId": "s", "message": "Which?",
                          "requestedSchema": schema});
        let content = json!({"a": "é"});
        for (answer, wanted) in [
            (
                Some(&content),
                json!({"action": "accept", "content": content}),
            ),
            (None, json!({"action": "decline"})),
        ] {
            let mut acp = prompted();
            let (item, asked) = asked(&mut acp, &ask(form.clone()));
            let message = "Which?".into();
            let schema = schema.clone();
            assert_eq!(asked, Ask::Question { message, schema });
            let sent: Value = serde_json::from_str(&acp.answer(&item, answer).unwrap()).unwrap();
            assert_eq!(sent["result"], wanted);
        }
        let mut acp = prompted();
        asked(&mut acp, &ask(form.clone()));
        assert!(acp.cancel()[1].contains(r#""action":"cancel""#));
        // Nobody can answer these.
        let page = json!({"mode": "url", "sessionId": "s", "message": "m", "url": "https://x"});
        let early = json!({"mode": "form", "requestId": 1, "message": "m"});
        for (mut acp, params) in [
            (prompted(), page),
            (ready(), form.clone()),
            (ready(), early),
        ] {
            let sent = acp.receive(&ask(params)).unwrap().send.remove(0);
            assert!(sent.contains(r#""action":"cancel""#), "{sent}");
        }
        let mut long = form.clone();
        long["message"] = json!("x".repeat(MAX_QUESTION));
        assert_eq!(prompted().receive(&ask(long)), Err(Fault::TooLarge));
        let mut empty = form;
        empty["requestedSchema"] = json!({});
        assert_eq!(prompted().receive(&ask(empty)), Err(Fault::Message));
    }

    #[test]
    fn a_request_is_shown_whole_or_says_what_is_missing() {
        let tool = |title: &str, input: &str| json!({"toolCallId": "a", "title": title, "rawInput": input});
        let long = format!("BEGIN{}END", "\u{1}é".repeat(40_000));
        for (title, input) in [("run", &*long), (&*long, "x")] {
            let ask = asks(json!(1), tool(title, input), both());
            let (_, ask) = asked(&mut prompted(), &ask);
            assert!(json!(ask).to_string().len() < 60 * 1024);
            let Ask::Permission {
                title,
                detail,
                omitted,
                ..
            } = ask
            else {
                panic!()
            };
            assert!(omitted > 0 && detail.contains(&format!("[{omitted} bytes omitted]")));
            assert!(detail.contains("BEGIN") && title.len() <= MAX_TITLE);
        }
        let option =
            |id: &str, name: &str, kind: &str| json!({"optionId": id, "name": name, "kind": kind});
        let same = option("y", "Yes", "allow_once");
        for (options, fault) in [
            (json!([same, same]), Fault::Message),
            (json!([option("", "Yes", "allow_once")]), Fault::Message),
            (json!([option("y", "Yes", "allow_all")]), Fault::Message),
            (json!(null), Fault::Message),
            (json!([option("y", &long, "allow_once")]), Fault::TooLarge),
        ] {
            let ask = asks(json!(1), tool("run", "x"), options);
            assert_eq!(prompted().receive(&ask), Err(fault));
        }
        // Neither the same ID twice nor requests without end.
        let mut acp = prompted();
        let ask = |id: usize| asks(json!(id), tool("run", "x"), json!([]));
        (0..MAX_ASKED).for_each(|id| assert!(acp.receive(&ask(id)).is_ok()));
        assert_eq!(acp.receive(&ask(0)), Err(Fault::Message));
        assert_eq!(acp.receive(&ask(MAX_ASKED)), Err(Fault::TooLarge));
    }

    #[test]
    fn what_poimen_does_not_understand_is_a_fault() {
        let mut acp = prompted();
        let note = line(json!({"method": "_vendor/note", "params": {}}));
        assert_eq!(acp.receive(&note).unwrap(), Step::default());
        let ask = line(json!({"id": 1, "method": "_vendor/ask"}));
        assert!(acp.receive(&ask).unwrap().send[0].contains("-32601"));
        for bad in [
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
        acp.cancel();
        assert_eq!(acp.steer("s", "x"), None);
    }

    #[test]
    fn the_mode_changes_during_a_turn_only_when_the_user_accepts_it() {
        let options = json!([
            {"optionId": "yes", "name": "Yes", "kind": "allow_once"},
            {"optionId": "no", "name": "No", "kind": "reject_once"},
        ]);
        let ask = |kind: &str| {
            let call = json!({"toolCallId": "t", "title": "Plan", "kind": kind});
            let params = json!({"sessionId": "s", "toolCall": call, "options": options});
            line(json!({"id": 7, "method": "session/request_permission", "params": params}))
        };
        let change = |mode| update("current_mode_update", json!({"currentModeId": mode}));
        let after = |kind, answer: &str, mode| {
            let mut acp = prompted();
            acp.allow(vec!["ask".into(), "write".into()]);
            acp.receive(&ask(kind)).unwrap();
            let item = acp.asked.keys().next().unwrap().clone();
            acp.answer(&item, Some(&json!(answer))).unwrap();
            (acp.receive(&change(mode)).err(), acp)
        };
        let (fault, mut acp) = after("switch_mode", "yes", "write");
        assert_eq!((fault, acp.mode()), (None, Some("write")));
        // It was for once, and the next turn can go back.
        assert_eq!(acp.receive(&change("ask")), Err(Fault::Mode));
        acp.receive(&result(&acp, json!({"stopReason": "end_turn"})))
            .unwrap();
        assert!(acp.set_mode("ask").unwrap().is_some());
        for (kind, answer, mode) in [
            ("switch_mode", "no", "write"),
            ("switch_mode", "yes", "auto"),
            ("execute", "yes", "write"),
        ] {
            let (fault, _) = after(kind, answer, mode);
            assert_eq!(fault, Some(Fault::Mode), "{kind} {answer} {mode}");
        }
        // Not after the end of the turn either.
        let (_, mut acp) = after("switch_mode", "yes", "ask");
        acp.receive(&result(&acp, json!({"stopReason": "end_turn"})))
            .unwrap();
        assert_eq!(acp.receive(&change("write")), Err(Fault::Mode));
    }

    #[test]
    fn an_agent_can_end_its_turn_after_a_rejection() {
        let options = json!([
            {"optionId": "yes", "name": "Yes", "kind": "allow_once"},
            {"optionId": "no", "name": "No", "kind": "reject_once"},
        ]);
        for (answer, ending) in [
            (Some("no"), Ending::Cancelled),
            (None, Ending::Cancelled),
            (Some("yes"), Ending::Failed),
        ] {
            let mut acp = prompted();
            let params =
                json!({"sessionId": "s", "toolCall": {"toolCallId": "t"}, "options": options});
            let ask = json!({"id": 7, "method": "session/request_permission", "params": params});
            acp.receive(&line(ask)).unwrap();
            let item = acp.asked.keys().next().unwrap().clone();
            acp.answer(&item, answer.map(|a| json!(a)).as_ref())
                .unwrap();
            let end = acp.receive(&result(&acp, json!({"stopReason": "cancelled"})));
            let last = end.unwrap().events.pop();
            assert_eq!(last, Some(AgentEvent::EndTurn(ending)), "{answer:?}");
        }
    }

    #[test]
    fn an_adapter_older_than_the_tried_one_does_not_start() {
        let start = |name: &str, version: Value| {
            let (mut acp, _) = Acp::start("/w", "ask");
            let agent = json!({"name": format!("@agentclientprotocol/{name}"), "version": version});
            let first = json!({"protocolVersion": 1, "agentInfo": agent});
            acp.receive(&result(&acp, first)).err()
        };
        for good in ["2.18.0", "2.18.1", "2.100.0", "3.0.0-beta.1"] {
            assert_eq!(start("codex-acp", json!(good)), None, "{good}");
        }
        for bad in [
            json!("2.17.9"),
            json!("2.9.0"),
            json!("2.18"),
            json!("x"),
            json!(null),
        ] {
            let fault = Some(Fault::Old("codex-acp 2.18.0"));
            assert_eq!(start("codex-acp", bad.clone()), fault, "{bad}");
        }
        assert_eq!(
            start("claude-agent-acp", json!("0.99.1"))
                .unwrap()
                .to_string(),
            "This agent is too old. Install claude-agent-acp 0.119.2 or later."
        );
        assert_eq!(start("another", json!("0.0.1")), None);
    }

    #[test]
    fn news_that_nobody_has_to_answer_changes_nothing() {
        let mut acp = prompted();
        for method in [
            "auth/status_update",
            "quota/status_update",
            "_x",
            "$/x",
            "new/one",
        ] {
            let news = line(json!({"method": method, "params": {"accounts": ["SECRET"]}}));
            assert_eq!(acp.receive(&news).unwrap(), Step::default(), "{method}");
        }
        // But a new request is something that the agent waits for.
        let asks = line(json!({"id": 1, "method": "new/one", "params": {"sessionId": "s"}}));
        assert_eq!(acp.receive(&asks), Err(Fault::Message));
    }

    #[test]
    fn the_output_of_a_command_of_codex_is_kept() {
        let mut acp = prompted();
        let screen = json!([{"type": "terminal", "terminalId": "t"}]);
        let part = |status: &str, data: &str| {
            let meta = json!({"terminal_output_delta": {"data": data}});
            json!({"toolCallId": "t", "status": status, "content": screen, "_meta": meta})
        };
        acp.receive(&update("tool_call", part("in_progress", "one\n")))
            .unwrap();
        let step = acp.receive(&update("tool_call_update", part("failed", "two\n")));
        let text = |e: &AgentEvent| match e {
            AgentEvent::Text { item, text } if item == "result:t" => Some(text.clone()),
            _ => None,
        };
        let all: Vec<_> = step.unwrap().events.iter().filter_map(text).collect();
        assert_eq!(all, ["one\ntwo\n"]);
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

#[cfg(test)]
mod iso_tests {
    use super::iso_ms;

    #[test]
    fn only_a_complete_utc_time_is_read() {
        assert_eq!(iso_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(iso_ms("2026-12-28T10:12:47.000Z"), Some(1_798_452_767_000));
        assert_eq!(iso_ms("2000-02-29T12:00:00.5Z"), Some(951_825_600_500));
        for bad in [
            "2026-12-28T10:12:47+01:00",
            "2026-13-01T00:00:00Z",
            "tomorrow",
            "2026-12-28 10:12:47Z",
            "",
        ] {
            assert_eq!(iso_ms(bad), None, "{bad}");
        }
    }
}
