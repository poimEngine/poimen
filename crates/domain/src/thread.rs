//! A conversation with an agent. A thread holds turns, a turn holds items, and
//! everything that happens is one event with the next number of its thread.
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use uuid::Uuid;

/// A tool result keeps this many bytes: its beginning and its end.
pub const MAX_TOOL_RESULT: usize = 64 * 1024;
/// Longest text in one event. It fits one frame even fully escaped.
pub const MAX_EVENT_TEXT: usize = 8 * 1024;
/// The key in the spec of the resources that belong to a conversation.
pub const THREAD_MARK: &str = "poimen_thread";
pub const MAX_THREAD_TITLE: usize = 1024;
/// Bytes in the name of an item. Providers choose some of them.
pub const MAX_ITEM_NAME: usize = 256;

/// The item of a correction: this and the UID of its request.
pub const STEER_ITEM: &str = "steer:";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ItemKind {
    UserMessage,
    AgentMessage,
    /// The summary the provider publishes, never the private reasoning.
    ReasoningSummary,
    ToolCall,
    ToolResult,
    Plan,
    Request,
    Error,
    /// Written by Poimen, not by the agent: for example that it could not go on
    /// with its earlier session and got a summary instead.
    Notice,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum Ending {
    Done,
    Failed,
    Cancelled,
}

impl Ending {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// What the agent means with an option. It never says what the option covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ChoiceKind {
    AllowOnce,
    /// The agent remembers it, maybe after this conversation.
    AllowAlways,
    RejectOnce,
    RejectAlways,
}

impl ChoiceKind {
    pub fn allows(self) -> bool {
        matches!(self, Self::AllowOnce | Self::AllowAlways)
    }
}

/// An option in the words of the agent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct Choice {
    pub id: String,
    pub name: String,
    pub kind: ChoiceKind,
}

/// What the agent wants to know before it goes on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Ask {
    /// Whether it may use a tool.
    Permission {
        title: String,
        /// The command, the changes or the arguments of the tool.
        detail: String,
        /// Bytes of the detail that were not kept. A mark is in their place.
        omitted: u64,
        options: Vec<Choice>,
    },
    /// A form to fill in.
    Question {
        message: String,
        /// The `requestedSchema` of the agent, as in ACP and MCP: an object with
        /// text, numbers, yes or no, and one or several of a list.
        schema: Value,
    },
}

impl Ask {
    pub fn title(&self) -> &str {
        match self {
            Self::Permission { title, .. } => title,
            Self::Question { message, .. } => message,
        }
    }
}

/// Whether `content` fills in the form: no unknown field, none missing, and
/// only values that the agent offered. `pattern` and `format` are not checked.
pub fn fills(schema: &Value, content: &Map<String, Value>) -> bool {
    let required = schema["required"].as_array().into_iter().flatten();
    required
        .filter_map(Value::as_str)
        .all(|name| content.contains_key(name))
        && content
            .iter()
            .all(|(name, value)| fits(&schema["properties"][name], value))
}

fn fits(field: &Value, value: &Value) -> bool {
    let within = |size: usize, min: &str, max: &str| {
        let size = size as u64;
        field[min].as_u64().is_none_or(|min| size >= min)
            && field[max].as_u64().is_none_or(|max| size <= max)
    };
    match (field["type"].as_str(), value) {
        (Some("boolean"), Value::Bool(_)) => true,
        (Some("string"), Value::String(text)) => {
            within(text.chars().count(), "minLength", "maxLength")
                && offers(field, "oneOf", text).unwrap_or(true)
        }
        (Some("array"), Value::Array(all)) => {
            within(all.len(), "minItems", "maxItems")
                && all.iter().enumerate().all(|(n, one)| {
                    let offered = one
                        .as_str()
                        .and_then(|t| offers(&field["items"], "anyOf", t));
                    offered == Some(true) && !all[..n].contains(one)
                })
        }
        (Some(kind @ ("integer" | "number")), Value::Number(number)) => {
            let bound = |key: &str| field[key].as_f64();
            (kind == "number" || number.is_i64())
                && number.as_f64().is_some_and(|n| {
                    bound("minimum").is_none_or(|min| n >= min)
                        && bound("maximum").is_none_or(|max| n <= max)
                })
        }
        _ => false,
    }
}

/// Whether `text` is in the list of the field, if it has one.
fn offers(field: &Value, titled: &str, text: &str) -> Option<bool> {
    let titled = field[titled].as_array();
    let plain = field["enum"].as_array();
    if titled.is_none() && plain.is_none() {
        return None;
    }
    let titled = titled.into_iter().flatten().map(|o| &o["const"]);
    let mut all = titled.chain(plain.into_iter().flatten());
    Some(all.any(|o| o == text))
}

/// `item` is unique in its turn. A result has the item of its call in `of`, and
/// so does a request about a tool.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ThreadChange {
    TurnStarted,
    ItemOpened {
        item: String,
        kind: ItemKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        of: Option<String>,
    },
    /// More text for an open item. It never replaces the text before it.
    ItemText {
        item: String,
        text: String,
    },
    /// Bytes of a tool result that were not kept, at this place in its text.
    ItemOmitted {
        item: String,
        bytes: u64,
    },
    ItemClosed {
        item: String,
        ending: Ending,
    },
    /// The turn's open items end with it.
    TurnEnded {
        ending: Ending,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ThreadEvent {
    /// Starts at 1 in every thread, without gaps. It is the read cursor.
    pub seq: u64,
    pub turn: Uuid,
    pub change: ThreadChange,
}

/// What an adapter understood in one message of the agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentEvent {
    /// The provider's own ID for the conversation. Only a reference.
    ProviderSession(String),
    Open {
        item: String,
        kind: ItemKind,
        of: Option<String>,
    },
    /// A tool result comes whole, in one text.
    Text {
        item: String,
        text: String,
    },
    Close {
        item: String,
        ending: Ending,
    },
    /// An open item that only the user closes. `Close` withdraws it.
    Ask {
        item: String,
        of: Option<String>,
        ask: Ask,
    },
    /// What the provider reported about the cost of the turn. Every field it
    /// leaves out stays `None`: unknown, never zero.
    Usage(Usage),
    /// The provider refused the turn because the account reached its usage
    /// limit (P69). `resets_at_ms` only when the provider said when, as a time.
    Limit {
        resets_at_ms: Option<i64>,
    },
    EndTurn(Ending),
}

/// Usage as the provider reported it (P68). Nothing here is estimated.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct Usage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Tokens of this turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_read_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_write_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thought_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u64>,
    /// Tokens in the context window after the turn, and its size.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_used: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_size: Option<u64>,
    /// What the whole provider session has cost so far, as a decimal text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_cost: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
}

/// Split where a character starts, `size` bytes at most.
pub fn chunks(mut text: &str, size: usize) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        let (part, rest) = text.split_at(text.floor_char_boundary(size));
        text = rest;
        (!part.is_empty()).then_some(part)
    })
}

/// The beginning, the bytes left out and the end of a tool result.
pub fn clip(text: &str) -> (&str, u64, &str) {
    if text.len() <= MAX_TOOL_RESULT {
        return (text, 0, "");
    }
    let head = text.floor_char_boundary(MAX_TOOL_RESULT / 2);
    let tail = text.ceil_char_boundary(text.len() - MAX_TOOL_RESULT / 2);
    (&text[..head], (tail - head) as u64, &text[tail..])
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_form_takes_only_what_the_agent_offered() {
        let schema = json!({"required": ["one"], "properties": {
            "one": {"type": "string", "oneOf": [{"const": "a", "title": "A"}]},
            "plain": {"type": "string", "enum": ["x"]},
            "text": {"type": "string", "minLength": 2, "maxLength": 3},
            "many": {"type": "array", "minItems": 1, "maxItems": 2,
                     "items": {"anyOf": [{"const": "a"}, {"const": "b"}, {"const": "c"}]}},
            "listed": {"type": "array", "items": {"type": "string", "enum": ["x"]}},
            "open": {"type": "array", "items": {}},
            "whole": {"type": "integer", "minimum": 1, "maximum": 3},
            "real": {"type": "number", "minimum": 0.5},
            "yes": {"type": "boolean"},
            "new": {"type": "telepathy"}
        }});
        let fills = |mut content: Value| {
            let content = content.as_object_mut().unwrap();
            content.entry("one").or_insert(json!("a"));
            super::fills(&schema, content)
        };
        for good in [
            json!({}),
            json!({"plain": "x", "text": "éé", "many": ["b", "a"], "listed": ["x"]}),
            json!({"whole": 3, "real": 0.5, "yes": false}),
            json!({"real": 7}),
        ] {
            assert!(fills(good.clone()), "{good}");
        }
        for bad in [
            json!({"one": "A"}),
            json!({"one": null}),
            json!({"plain": "y"}),
            json!({"text": "é"}),
            json!({"text": "long"}),
            json!({"many": []}),
            json!({"many": ["a", "a"]}),
            json!({"many": ["a", "b", "c"]}),
            json!({"many": ["d"]}),
            json!({"many": "a"}),
            json!({"listed": ["y"]}),
            json!({"open": ["x"]}),
            json!({"whole": 4}),
            json!({"whole": 0}),
            json!({"whole": 1.5}),
            json!({"real": 0.4}),
            json!({"yes": "true"}),
            json!({"new": "x"}),
            json!({"unknown": "x"}),
        ] {
            assert!(!fills(bad.clone()), "{bad}");
        }
        assert!(!super::fills(&schema, &Map::new()));
    }

    #[test]
    fn text_is_cut_only_where_a_character_starts() {
        let text = "aé€😀".repeat(5_000);
        assert_eq!(chunks(&text, 7).collect::<String>(), text);
        assert!(chunks(&text, 7).all(|c| c.len() <= 7));
        assert_eq!(chunks("", 7).count(), 0);
        assert_eq!(clip("short"), ("short", 0, ""));
        let long = "é€😀".repeat(20_000);
        let (head, omitted, tail) = clip(&long);
        assert!(long.starts_with(head) && long.ends_with(tail));
        assert!(head.len() + tail.len() <= MAX_TOOL_RESULT);
        assert_eq!(head.len() + tail.len() + omitted as usize, long.len());
    }
}
