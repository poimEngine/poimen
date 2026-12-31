//! Shared flow documents (v1 DAG and v2 event-driven graphs and v3 relationships).
//! Reading, checking and writing a graph are pure operations.
//! No role resolution, command strings or execution authority.
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub const VERSION: u32 = 1;
pub const VERSION_V2: u32 = 2;
pub const VERSION_V3: u32 = 3;

mod relations;
pub use relations::*;
pub const MAX_DOCUMENT_BYTES: usize = 1024 * 1024;
pub const MAX_NODES: usize = 128;
pub const MAX_EDGES: usize = 512;
pub const MAX_TOPICS: usize = 64;
pub const MAX_TOPIC_PARTITIONS: u32 = 64;
pub const MAX_TOPIC_MESSAGES: u32 = 100_000;
pub const MAX_DESCRIPTION_BYTES: usize = 512;
pub const MAX_GUIDE_FIELD_BYTES: usize = 1024;
pub const MAX_PERSONA_BYTES: usize = 16 * 1024;
pub const MIN_REPLICAS: u32 = 1;
pub const MAX_REPLICAS: u32 = 32;
pub const DEFAULT_MAX_ATTEMPTS: u32 = 3;
pub const MAX_NODE_ATTEMPTS: u32 = 10;
pub const MIN_NODE_TIMEOUT_SECS: u64 = 1;
pub const DEFAULT_NODE_TIMEOUT_SECS: u64 = 900;
pub const MAX_NODE_TIMEOUT_SECS: u64 = 7200;

fn default_output() -> String {
    "text".into()
}

fn default_topic_partitions() -> u32 {
    1
}

fn is_false(v: &bool) -> bool {
    !*v
}

#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum FlowKind {
    #[default]
    Dag,
    OrchestratorWorker,
    Hierarchical,
    Blackboard,
    Market,
}

impl FlowKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dag => "dag",
            Self::OrchestratorWorker => "orchestrator-worker",
            Self::Hierarchical => "hierarchical",
            Self::Blackboard => "blackboard",
            Self::Market => "market",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s {
            "dag" => Some(Self::Dag),
            "orchestrator-worker" => Some(Self::OrchestratorWorker),
            "hierarchical" => Some(Self::Hierarchical),
            "blackboard" => Some(Self::Blackboard),
            "market" => Some(Self::Market),
            _ => None,
        }
    }
}

#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
pub struct TopicSpec {
    pub name: String,
    #[serde(default = "default_topic_partitions")]
    pub partitions: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_messages: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticSeverity {
    Error,
    Warning,
}

#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Diagnostic {
    pub severity: DiagnosticSeverity,
    pub path: String,
    pub code: String,
    pub message: String,
}

impl Diagnostic {
    pub fn error(
        path: impl Into<String>,
        code: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            severity: DiagnosticSeverity::Error,
            path: path.into(),
            code: code.into(),
            message: message.into(),
        }
    }

    pub fn warning(
        path: impl Into<String>,
        code: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            severity: DiagnosticSeverity::Warning,
            path: path.into(),
            code: code.into(),
            message: message.into(),
        }
    }

    pub fn is_error(&self) -> bool {
        self.severity == DiagnosticSeverity::Error
    }
}

#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Flow {
    pub version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<FlowKind>,
    pub coordinator: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when_to_use: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub example: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_attempts: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub topics: Vec<TopicSpec>,
    pub nodes: Vec<Node>,
    #[serde(default)]
    pub edges: Vec<Edge>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relations: Vec<Relation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<Note>,
}

/// Portable launch dependencies. Local accounts, model catalogs and host grants
/// belong to the executing machine and cannot be deserialized into this type.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BindingRequirements {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billing: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<String>,
}

#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Node {
    pub id: String,
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires: Option<BindingRequirements>,
    /// Optional per-node persona instructions (up to 16 KiB). Always treated as untrusted data;
    /// never grants permissions, commands, or elevated ceilings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persona: Option<String>,
    /// Optional replica count (1..=32) sharing a consumer group when running in v2.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replicas: Option<u32>,
    /// Optional consumer group name for replicated/subscribed nodes (defaults to `node.id`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consumer_group: Option<String>,
    /// Marks entry nodes that launch immediately when a v2 event-driven flow starts.
    #[serde(default, skip_serializing_if = "is_false")]
    pub start: bool,
    /// Optional vendor override within the role's allowed capabilities and limits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor: Option<String>,
    /// Optional model hint within the role's allowed limits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Declared topic names this node publishes to (v2).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub publishes: Vec<String>,
    /// Declared topic names this node consumes from (v2).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub consumes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inputs: Vec<Input>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outputs: Vec<Input>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub join: Option<Join>,
    #[serde(default = "default_output")]
    pub output: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<Position>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_attempts: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_permission_ceiling: Option<String>,
}

impl Node {
    pub fn simple(
        id: impl Into<String>,
        role: impl Into<String>,
        output: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            role: role.into(),
            requires: None,
            persona: None,
            replicas: None,
            consumer_group: None,
            start: false,
            vendor: None,
            model: None,
            publishes: Vec::new(),
            consumes: Vec::new(),
            inputs: Vec::new(),
            outputs: Vec::new(),
            join: None,
            output: output.into(),
            position: None,
            max_attempts: None,
            timeout_secs: None,
            max_permission_ceiling: None,
        }
    }

    pub fn effective_replicas(&self) -> u32 {
        self.replicas.unwrap_or(1)
    }

    pub fn effective_consumer_group(&self) -> &str {
        self.consumer_group.as_deref().unwrap_or(self.id.as_str())
    }
}

#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
pub struct Input {
    pub name: String,
    pub format: String,
}

#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Position {
    pub x: i32,
    pub y: i32,
}

#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
pub struct Edge {
    pub from: String,
    pub to: String,
    pub input: String,
}

fn name(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

fn format_id(s: &str) -> bool {
    (1..=128).contains(&s.len())
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.' | b'/' | b'+'))
}

pub fn model_id(s: &str) -> bool {
    (1..=128).contains(&s.len())
        && !s.starts_with('-')
        && s.bytes()
            .all(|c| c.is_ascii_graphic() && !c.is_ascii_whitespace())
}

fn valid_ceiling(s: &str) -> bool {
    matches!(s, "deny" | "ask" | "edit" | "full")
}

fn valid_text_block(s: &str, max_bytes: usize, allow_tabs: bool) -> bool {
    !s.trim().is_empty()
        && s.len() <= max_bytes
        && s.chars()
            .all(|c| !c.is_control() || c == '\n' || (allow_tabs && matches!(c, '\t' | '\r')))
}

fn push_attempts_diag(diags: &mut Vec<Diagnostic>, attempts: u32, path: &str, label: &str) {
    if !(1..=MAX_NODE_ATTEMPTS).contains(&attempts) {
        diags.push(Diagnostic::error(
            path,
            "invalid_max_attempts",
            format!("{label} max_attempts ({attempts}) must be within 1..={MAX_NODE_ATTEMPTS}"),
        ));
    }
}

fn push_timeout_diag(diags: &mut Vec<Diagnostic>, timeout_secs: u64, path: &str, label: &str) {
    if !(MIN_NODE_TIMEOUT_SECS..=MAX_NODE_TIMEOUT_SECS).contains(&timeout_secs) {
        diags.push(Diagnostic::error(
            path,
            "invalid_timeout_secs",
            format!(
                "{label} timeout_secs ({timeout_secs}) must be within {MIN_NODE_TIMEOUT_SECS}..={MAX_NODE_TIMEOUT_SECS}"
            ),
        ));
    }
}

impl Flow {
    pub fn effective_kind(&self) -> FlowKind {
        self.kind.unwrap_or(FlowKind::Dag)
    }

    pub fn is_v2(&self) -> bool {
        self.version == VERSION_V2
    }

    pub fn requires_bindings(&self) -> bool {
        self.nodes.iter().any(|node| node.requires.is_some())
    }

    pub fn is_event_driven(&self) -> bool {
        self.is_v2() && (!self.topics.is_empty() || self.effective_kind() != FlowKind::Dag)
    }

    pub fn effective_max_attempts(&self, node: &Node) -> u32 {
        node.max_attempts
            .or(self.max_attempts)
            .unwrap_or(DEFAULT_MAX_ATTEMPTS)
    }

    pub fn effective_timeout_secs(&self, node: &Node) -> u64 {
        node.timeout_secs
            .or(self.timeout_secs)
            .unwrap_or(DEFAULT_NODE_TIMEOUT_SECS)
    }

    pub fn from_json_unchecked(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() > MAX_DOCUMENT_BYTES {
            return Err("flow exceeds 1 MiB".into());
        }
        serde_json::from_slice(bytes).map_err(|e| e.to_string())
    }

    pub fn from_json(bytes: &[u8]) -> Result<Self, String> {
        let flow = Self::from_json_unchecked(bytes)?;
        flow.validate()?;
        Ok(flow)
    }

    pub fn to_json(&self) -> Result<Vec<u8>, String> {
        self.validate()?;
        let data = serde_json::to_vec(self).map_err(|e| e.to_string())?;
        if data.len() > MAX_DOCUMENT_BYTES {
            return Err("flow exceeds 1 MiB".into());
        }
        Ok(data)
    }

    /// Validate the flow and return every diagnostic (errors and warnings) with exact field paths.
    pub fn diagnostics(&self) -> Vec<Diagnostic> {
        let mut diags = Vec::new();
        if !matches!(self.version, VERSION | VERSION_V2 | VERSION_V3) {
            diags.push(Diagnostic::error(
                "version",
                "unsupported_version",
                format!("unsupported flow version {}", self.version),
            ));
        }

        if self.version != VERSION_V3 {
            for (field, present) in [
                ("relations", !self.relations.is_empty()),
                ("notes", !self.notes.is_empty()),
            ] {
                if present {
                    diags.push(Diagnostic::error(
                        field,
                        "requires_v3",
                        format!("{field} requires flow version 3"),
                    ));
                }
            }
        }

        if let Some(desc) = &self.description
            && !valid_text_block(desc, MAX_DESCRIPTION_BYTES, false)
        {
            diags.push(Diagnostic::error(
                "description",
                "invalid_description",
                format!(
                    "invalid flow description (must be 1..={MAX_DESCRIPTION_BYTES} non-control bytes)"
                ),
            ));
        }
        for (field, val, max) in [
            ("summary", &self.summary, MAX_DESCRIPTION_BYTES),
            ("when_to_use", &self.when_to_use, MAX_GUIDE_FIELD_BYTES),
            ("example", &self.example, MAX_GUIDE_FIELD_BYTES),
        ] {
            if let Some(text) = val {
                if self.version == VERSION {
                    diags.push(Diagnostic::error(
                        field,
                        "requires_v2",
                        format!("field '{field}' requires flow version 2"),
                    ));
                } else if !valid_text_block(text, max, true) {
                    diags.push(Diagnostic::error(
                        field,
                        "invalid_guide_field",
                        format!("invalid '{field}' (must be 1..={max} non-control bytes)"),
                    ));
                }
            }
        }
        if self.version == VERSION {
            if self.kind.is_some() {
                diags.push(Diagnostic::error(
                    "kind",
                    "requires_v2",
                    "field 'kind' requires flow version 2",
                ));
            }
            if !self.topics.is_empty() {
                diags.push(Diagnostic::error(
                    "topics",
                    "requires_v2",
                    "field 'topics' requires flow version 2",
                ));
            }
        }
        if let Some(attempts) = self.max_attempts {
            push_attempts_diag(&mut diags, attempts, "max_attempts", "flow");
        }
        if let Some(timeout) = self.timeout_secs {
            push_timeout_diag(&mut diags, timeout, "timeout_secs", "flow");
        }
        if self.nodes.len() > MAX_NODES {
            diags.push(Diagnostic::error(
                "nodes",
                "too_many_nodes",
                format!("flow exceeds maximum of {MAX_NODES} nodes"),
            ));
        }
        if self.edges.len() > MAX_EDGES {
            diags.push(Diagnostic::error(
                "edges",
                "too_many_edges",
                format!("flow exceeds maximum of {MAX_EDGES} edges"),
            ));
        }
        if self.topics.len() > MAX_TOPICS {
            diags.push(Diagnostic::error(
                "topics",
                "too_many_topics",
                format!("flow exceeds maximum of {MAX_TOPICS} topics"),
            ));
        }

        // Validate declared topics.
        let mut topics = BTreeMap::<&str, (usize, &TopicSpec)>::new();
        for (ti, topic) in self.topics.iter().enumerate() {
            let base = format!("topics[{ti}]");
            if !name(&topic.name) {
                diags.push(Diagnostic::error(
                    format!("{base}.name"),
                    "invalid_topic_name",
                    format!("invalid topic name {:?}", topic.name),
                ));
            } else if topics.insert(topic.name.as_str(), (ti, topic)).is_some() {
                diags.push(Diagnostic::error(
                    format!("{base}.name"),
                    "duplicate_topic",
                    format!("duplicate topic {}", topic.name),
                ));
            }
            if !(1..=MAX_TOPIC_PARTITIONS).contains(&topic.partitions) {
                diags.push(Diagnostic::error(
                    format!("{base}.partitions"),
                    "invalid_partitions",
                    format!(
                        "topic {} partitions ({}) must be within 1..={MAX_TOPIC_PARTITIONS}",
                        topic.name, topic.partitions
                    ),
                ));
            }
            if let Some(limit) = topic.max_messages
                && !(1..=MAX_TOPIC_MESSAGES).contains(&limit)
            {
                diags.push(Diagnostic::error(
                    format!("{base}.max_messages"),
                    "invalid_max_messages",
                    format!(
                        "topic {} max_messages ({limit}) must be within 1..={MAX_TOPIC_MESSAGES}",
                        topic.name
                    ),
                ));
            }
            if let Some(desc) = &topic.description
                && !valid_text_block(desc, MAX_DESCRIPTION_BYTES, false)
            {
                diags.push(Diagnostic::error(
                    format!("{base}.description"),
                    "invalid_description",
                    format!("invalid description on topic {:?}", topic.name),
                ));
            }
        }

        // Validate nodes.
        let mut nodes = BTreeMap::<&str, (usize, &Node)>::new();
        let mut ports = BTreeMap::<(&str, &str), (usize, usize, &String)>::new();
        let mut degree = BTreeMap::<&str, usize>::new();
        let mut topic_publishers = BTreeMap::<&str, BTreeSet<&str>>::new();
        let mut topic_consumers = BTreeMap::<&str, BTreeSet<&str>>::new();

        let bound = self.requires_bindings();
        for (ni, n) in self.nodes.iter().enumerate() {
            let base = format!("nodes[{ni}]");
            let id = n.id.as_str();
            if bound && n.requires.is_none() {
                diags.push(Diagnostic::error(
                    format!("{base}.requires"),
                    "unbound_node",
                    format!("Add local binding requirements to {id}"),
                ));
            }
            if let Some(req) = &n.requires {
                if req
                    .billing
                    .as_deref()
                    .is_some_and(|b| !matches!(b, "subscription" | "api_key" | "cloud"))
                {
                    diags.push(Diagnostic::error(
                        format!("{base}.requires.billing"),
                        "invalid_billing",
                        "Choose subscription, api_key or cloud billing",
                    ));
                }
                if !self.is_event_driven() && self.version != VERSION_V3 {
                    diags.push(Diagnostic::error(
                        format!("{base}.requires"),
                        "binding_runtime",
                        "Use an event or relationship pattern to launch a locally bound team",
                    ));
                }
                for (field, values) in
                    [("skills", &req.skills), ("capabilities", &req.capabilities)]
                {
                    let mut seen = BTreeSet::new();
                    if values.len() > 64 || values.iter().any(|v| !name(v) || !seen.insert(v)) {
                        diags.push(Diagnostic::error(
                            format!("{base}.requires.{field}"),
                            "invalid_requirements",
                            "Use at most 64 distinct dependency names",
                        ));
                    }
                }
            }
            if !name(id) {
                diags.push(Diagnostic::error(
                    format!("{base}.id"),
                    "invalid_node_id",
                    format!("invalid id, role or output on node {id:?}"),
                ));
            }
            if !name(&n.role) {
                diags.push(Diagnostic::error(
                    format!("{base}.role"),
                    "invalid_node_role",
                    format!("invalid id, role or output on node {id:?}"),
                ));
            }
            if self.version != VERSION_V3 {
                for (field, present) in [
                    ("outputs", !n.outputs.is_empty()),
                    ("join", n.join.is_some()),
                ] {
                    if present {
                        diags.push(Diagnostic::error(
                            format!("{base}.{field}"),
                            "requires_v3",
                            format!("{field} requires flow version 3"),
                        ));
                    }
                }
            }
            if !self.valid_port_format(&n.output) {
                diags.push(Diagnostic::error(
                    format!("{base}.output"),
                    "invalid_node_output",
                    format!("invalid id, role or output on node {id:?}"),
                ));
            }
            if let Some(attempts) = n.max_attempts {
                push_attempts_diag(&mut diags, attempts, &format!("{base}.max_attempts"), id);
            }
            if let Some(timeout) = n.timeout_secs {
                push_timeout_diag(&mut diags, timeout, &format!("{base}.timeout_secs"), id);
            }
            if let Some(ceiling) = n.max_permission_ceiling.as_deref()
                && !valid_ceiling(ceiling)
            {
                diags.push(Diagnostic::error(
                    format!("{base}.max_permission_ceiling"),
                    "invalid_permission_ceiling",
                    format!("invalid max_permission_ceiling {ceiling:?} on node {id:?}"),
                ));
            }

            // V2-only per-node fields.
            if self.version == VERSION {
                if n.persona.is_some() {
                    diags.push(Diagnostic::error(
                        format!("{base}.persona"),
                        "requires_v2",
                        "node 'persona' requires flow version 2",
                    ));
                }
                if n.replicas.is_some() {
                    diags.push(Diagnostic::error(
                        format!("{base}.replicas"),
                        "requires_v2",
                        "node 'replicas' requires flow version 2",
                    ));
                }
                if n.consumer_group.is_some() {
                    diags.push(Diagnostic::error(
                        format!("{base}.consumer_group"),
                        "requires_v2",
                        "node 'consumer_group' requires flow version 2",
                    ));
                }
                if n.start {
                    diags.push(Diagnostic::error(
                        format!("{base}.start"),
                        "requires_v2",
                        "node 'start' requires flow version 2",
                    ));
                }
                if n.vendor.is_some() {
                    diags.push(Diagnostic::error(
                        format!("{base}.vendor"),
                        "requires_v2",
                        "node 'vendor' requires flow version 2",
                    ));
                }
                if n.model.is_some() {
                    diags.push(Diagnostic::error(
                        format!("{base}.model"),
                        "requires_v2",
                        "node 'model' requires flow version 2",
                    ));
                }
                if !n.publishes.is_empty() {
                    diags.push(Diagnostic::error(
                        format!("{base}.publishes"),
                        "requires_v2",
                        "node 'publishes' requires flow version 2",
                    ));
                }
                if !n.consumes.is_empty() {
                    diags.push(Diagnostic::error(
                        format!("{base}.consumes"),
                        "requires_v2",
                        "node 'consumes' requires flow version 2",
                    ));
                }
            } else {
                if let Some(persona) = &n.persona
                    && !valid_text_block(persona, MAX_PERSONA_BYTES, true)
                {
                    diags.push(Diagnostic::error(
                        format!("{base}.persona"),
                        "invalid_persona",
                        format!(
                            "node '{id}' persona must be 1..={MAX_PERSONA_BYTES} UTF-8 bytes without control characters"
                        ),
                    ));
                }
                if let Some(replicas) = n.replicas
                    && !(MIN_REPLICAS..=MAX_REPLICAS).contains(&replicas)
                {
                    diags.push(Diagnostic::error(
                        format!("{base}.replicas"),
                        "invalid_replicas",
                        format!(
                            "node '{id}' replicas ({replicas}) must be within {MIN_REPLICAS}..={MAX_REPLICAS}"
                        ),
                    ));
                }
                if let Some(group) = &n.consumer_group
                    && !name(group)
                {
                    diags.push(Diagnostic::error(
                        format!("{base}.consumer_group"),
                        "invalid_consumer_group",
                        format!("invalid consumer_group {group:?} on node '{id}'"),
                    ));
                }
                if let Some(vendor) = &n.vendor
                    && !name(vendor)
                {
                    diags.push(Diagnostic::error(
                        format!("{base}.vendor"),
                        "invalid_vendor",
                        format!("invalid vendor {vendor:?} on node '{id}'"),
                    ));
                }
                if let Some(model) = &n.model
                    && !(model_id(model)
                        || (n.requires.is_some()
                            && !model.trim().is_empty()
                            && model.len() <= 128
                            && model.chars().all(|c| !c.is_control())))
                {
                    diags.push(Diagnostic::error(
                        format!("{base}.model"),
                        "invalid_model",
                        format!("invalid model {model:?} on node '{id}'"),
                    ));
                }
                let mut seen_pub = BTreeSet::new();
                for (pi, t) in n.publishes.iter().enumerate() {
                    let p = format!("{base}.publishes[{pi}]");
                    if !seen_pub.insert(t.as_str()) {
                        diags.push(Diagnostic::error(
                            p,
                            "duplicate_publish_topic",
                            format!("node '{id}' lists published topic '{t}' more than once"),
                        ));
                    } else if !topics.contains_key(t.as_str()) {
                        diags.push(Diagnostic::error(
                            p,
                            "unknown_topic",
                            format!("node '{id}' publishes to undeclared topic '{t}'"),
                        ));
                    } else {
                        topic_publishers.entry(t.as_str()).or_default().insert(id);
                    }
                }
                let mut seen_sub = BTreeSet::new();
                for (si, t) in n.consumes.iter().enumerate() {
                    let p = format!("{base}.consumes[{si}]");
                    if !seen_sub.insert(t.as_str()) {
                        diags.push(Diagnostic::error(
                            p,
                            "duplicate_consume_topic",
                            format!("node '{id}' lists consumed topic '{t}' more than once"),
                        ));
                    } else if let Some((_, spec)) = topics.get(t.as_str()) {
                        topic_consumers.entry(t.as_str()).or_default().insert(id);
                        let replicas = n.effective_replicas();
                        if replicas > 1 && spec.partitions < replicas {
                            diags.push(Diagnostic::warning(
                                format!("{base}.replicas"),
                                "under_partitioned_topic",
                                format!(
                                    "node '{id}' has {replicas} replicas consuming topic '{t}' with only {} partition(s); extra replicas will stay idle",
                                    spec.partitions
                                ),
                            ));
                        }
                    } else {
                        diags.push(Diagnostic::error(
                            p,
                            "unknown_topic",
                            format!("node '{id}' consumes undeclared topic '{t}'"),
                        ));
                    }
                }
            }

            if nodes.insert(id, (ni, n)).is_some() {
                diags.push(Diagnostic::error(
                    format!("{base}.id"),
                    "duplicate_node",
                    format!("duplicate node {id}"),
                ));
            }
            degree.insert(id, n.inputs.len());
            for (ii, port) in n.inputs.iter().enumerate() {
                if !name(&port.name) || !self.valid_port_format(&port.format) {
                    diags.push(Diagnostic::error(
                        format!("{base}.inputs[{ii}]"),
                        "invalid_input",
                        format!("invalid input {id}.{:?}", port.name),
                    ));
                }
                if ports
                    .insert((id, port.name.as_str()), (ni, ii, &port.format))
                    .is_some()
                {
                    diags.push(Diagnostic::error(
                        format!("{base}.inputs[{ii}].name"),
                        "duplicate_input",
                        format!("duplicate input {id}.{}", port.name),
                    ));
                }
            }
        }

        if !nodes.contains_key(self.coordinator.as_str()) {
            diags.push(Diagnostic::error(
                "coordinator",
                "unknown_coordinator",
                format!("unknown coordinator {:?}", self.coordinator),
            ));
        }

        if self.version == VERSION_V3 {
            self.validate_relations(&mut diags, &nodes);
            return diags;
        }

        // Validate DAG edges.
        let mut outgoing = BTreeMap::<&str, BTreeSet<&str>>::new();
        let mut neighbors = BTreeMap::<&str, BTreeSet<&str>>::new();
        for (ei, edge) in self.edges.iter().enumerate() {
            let base = format!("edges[{ei}]");
            let (src, dst) = (edge.from.as_str(), edge.to.as_str());
            let source = nodes.get(src).map(|(_, n)| *n);
            if source.is_none() {
                diags.push(Diagnostic::error(
                    format!("{base}.from"),
                    "unknown_producer",
                    format!("unknown producer {src:?}"),
                ));
            }
            if !nodes.contains_key(dst) {
                diags.push(Diagnostic::error(
                    format!("{base}.to"),
                    "unknown_consumer",
                    format!("unknown consumer {dst:?}"),
                ));
            }
            if let Some(source) = source
                && nodes.contains_key(dst)
            {
                match ports.remove(&(dst, edge.input.as_str())) {
                    None => diags.push(Diagnostic::error(
                        format!("{base}.input"),
                        "unknown_or_connected_input",
                        format!("unknown or already connected input {dst}.{:?}", edge.input),
                    )),
                    Some((_, _, required)) => {
                        if required != &source.output {
                            diags.push(Diagnostic::error(
                                format!("{base}.input"),
                                "incompatible_format",
                                format!("incompatible format from {src} to {dst}.{}", edge.input),
                            ));
                        }
                    }
                }
                if !outgoing.entry(src).or_default().insert(dst) {
                    diags.push(Diagnostic::error(
                        base,
                        "duplicate_dependency",
                        format!("duplicate dependency {src} -> {dst}"),
                    ));
                }
                neighbors.entry(src).or_default().insert(dst);
                neighbors.entry(dst).or_default().insert(src);
            }
        }
        for ((node, input), (ni, ii, _)) in ports {
            diags.push(Diagnostic::error(
                format!("nodes[{ni}].inputs[{ii}]"),
                "missing_producer",
                format!("missing producer for {node}.{input}"),
            ));
        }

        // In v2, shared topics also connect producers and consumers in the communication graph.
        if self.is_v2() {
            for t in topics.keys() {
                let pubs = topic_publishers.get(t);
                let subs = topic_consumers.get(t);
                if let (Some(pubs), Some(subs)) = (pubs, subs) {
                    for &p in pubs {
                        for &s in subs {
                            if p != s {
                                neighbors.entry(p).or_default().insert(s);
                                neighbors.entry(s).or_default().insert(p);
                            }
                        }
                    }
                }
            }
        }

        // Connectivity check from coordinator.
        if nodes.contains_key(self.coordinator.as_str()) {
            let mut visited = BTreeSet::from([self.coordinator.as_str()]);
            let mut stack = vec![self.coordinator.as_str()];
            while let Some(node) = stack.pop() {
                for &next in neighbors.get(node).into_iter().flatten() {
                    if visited.insert(next) {
                        stack.push(next);
                    }
                }
            }
            for (&id, &(ni, _)) in &nodes {
                if !visited.contains(id) {
                    diags.push(Diagnostic::error(
                        format!("nodes[{ni}]"),
                        "disconnected_node",
                        format!(
                            "node {id} is disconnected from coordinator {}",
                            self.coordinator
                        ),
                    ));
                }
            }
        }

        // Mandatory edge dependency cycle check (applies to both v1 and v2 edges).
        let mut ready: Vec<_> = degree
            .iter()
            .filter_map(|(&k, &n)| (n == 0).then_some(k))
            .collect();
        while let Some(node) = ready.pop() {
            for &target in outgoing.get(node).into_iter().flatten() {
                if let Some(left) = degree.get_mut(target)
                    && *left > 0
                {
                    *left -= 1;
                    if *left == 0 {
                        ready.push(target);
                    }
                }
            }
        }
        for (id, remaining) in degree {
            if remaining != 0 {
                let path = nodes
                    .get(id)
                    .map(|(ni, _)| format!("nodes[{ni}]"))
                    .unwrap_or_else(|| "edges".into());
                diags.push(Diagnostic::error(
                    path,
                    "dependency_cycle",
                    format!("dependency cycle blocks {id}"),
                ));
            }
        }

        // V2 topology and hygiene rules.
        if self.is_v2() {
            self.validate_v2_topology(
                &mut diags,
                &topics,
                &nodes,
                &topic_publishers,
                &topic_consumers,
            );
        }

        diags
    }

    fn validate_v2_topology(
        &self,
        diags: &mut Vec<Diagnostic>,
        topics: &BTreeMap<&str, (usize, &TopicSpec)>,
        nodes: &BTreeMap<&str, (usize, &Node)>,
        topic_publishers: &BTreeMap<&str, BTreeSet<&str>>,
        topic_consumers: &BTreeMap<&str, BTreeSet<&str>>,
    ) {
        let kind = self.effective_kind();
        let starters: Vec<_> = self.nodes.iter().filter(|n| n.start).collect();

        // Orphan topic warnings.
        for (&tname, &(ti, _)) in topics {
            let has_pub = topic_publishers.get(tname).is_some_and(|s| !s.is_empty());
            let has_sub = topic_consumers.get(tname).is_some_and(|s| !s.is_empty());
            if !has_pub {
                diags.push(Diagnostic::warning(
                    format!("topics[{ti}]"),
                    "topic_without_publisher",
                    format!("topic '{tname}' has no publishing node"),
                ));
            }
            if !has_sub {
                diags.push(Diagnostic::warning(
                    format!("topics[{ti}]"),
                    "topic_without_consumer",
                    format!("topic '{tname}' has no consuming node"),
                ));
            }
        }

        // Warn on unbounded topic loops (directed cycle over node -> topic -> node where no topic sets max_messages).
        if !topics.is_empty() {
            let mut topic_adj = BTreeMap::<&str, Vec<(&str, &str)>>::new();
            for (&tname, pubs) in topic_publishers {
                if let Some(subs) = topic_consumers.get(tname) {
                    for &p in pubs {
                        for &s in subs {
                            topic_adj.entry(p).or_default().push((s, tname));
                        }
                    }
                }
            }
            let mut cyclic_unbounded = BTreeSet::new();
            for (&tname, &(ti, spec)) in topics {
                if spec.max_messages.is_some() {
                    continue;
                }
                // Check if any consumer of `tname` can reach any publisher of `tname` via topics.
                if let (Some(pubs), Some(subs)) =
                    (topic_publishers.get(tname), topic_consumers.get(tname))
                {
                    let mut visited = BTreeSet::new();
                    let mut stack: Vec<&str> = subs.iter().copied().collect();
                    while let Some(cur) = stack.pop() {
                        if pubs.contains(cur) {
                            cyclic_unbounded.insert((ti, tname));
                            break;
                        }
                        if visited.insert(cur)
                            && let Some(nexts) = topic_adj.get(cur)
                        {
                            for &(nxt, _) in nexts {
                                stack.push(nxt);
                            }
                        }
                    }
                }
            }
            for (ti, tname) in cyclic_unbounded {
                diags.push(Diagnostic::warning(
                    format!("topics[{ti}].max_messages"),
                    "unbounded_topic_loop",
                    format!(
                        "topic '{tname}' participates in an event loop without max_messages; set max_messages to bound iterations"
                    ),
                ));
            }
        }

        // Guide completeness warnings for v2 patterns.
        if self.summary.is_none() {
            diags.push(Diagnostic::warning(
                "summary",
                "missing_summary",
                "flow v2 should define 'summary' so operators can recognize its purpose",
            ));
        }
        if self.when_to_use.is_none() {
            diags.push(Diagnostic::warning(
                "when_to_use",
                "missing_when_to_use",
                "flow v2 should define 'when_to_use' guidance",
            ));
        }

        // Topology-specific rules.
        match kind {
            FlowKind::Dag => {
                if !self.topics.is_empty() && starters.is_empty() {
                    diags.push(Diagnostic::warning(
                        "nodes",
                        "missing_start_node",
                        "v2 DAG flow declares topics but no node has start = true",
                    ));
                }
            }
            FlowKind::OrchestratorWorker => {
                if self.topics.is_empty() {
                    diags.push(Diagnostic::error(
                        "topics",
                        "topology_requires_topics",
                        "orchestrator-worker flow requires at least one topic",
                    ));
                }
                if starters.is_empty() {
                    diags.push(Diagnostic::error(
                        "nodes",
                        "topology_requires_start",
                        "orchestrator-worker flow requires at least one node with start = true",
                    ));
                }
                if let Some(&(ci, coord)) = nodes.get(self.coordinator.as_str()) {
                    if coord.publishes.is_empty() {
                        diags.push(Diagnostic::error(
                            format!("nodes[{ci}].publishes"),
                            "orchestrator_must_publish",
                            format!(
                                "orchestrator '{}' must publish to at least one work topic",
                                coord.id
                            ),
                        ));
                    }
                    let has_worker = coord.publishes.iter().any(|t| {
                        topic_consumers
                            .get(t.as_str())
                            .is_some_and(|subs| subs.iter().any(|&s| s != coord.id.as_str()))
                    });
                    if !coord.publishes.is_empty() && !has_worker {
                        diags.push(Diagnostic::error(
                            "nodes",
                            "orchestrator_missing_worker",
                            "orchestrator-worker flow requires at least one worker consuming a topic published by the coordinator",
                        ));
                    }
                }
            }
            FlowKind::Hierarchical => {
                if self.nodes.len() < 3 {
                    diags.push(Diagnostic::error(
                        "nodes",
                        "hierarchical_requires_tiers",
                        "hierarchical flow requires at least 3 nodes (director, manager, specialist)",
                    ));
                }
                if self.topics.len() < 2 {
                    diags.push(Diagnostic::error(
                        "topics",
                        "hierarchical_requires_topics",
                        "hierarchical flow requires at least 2 topics separating tiers",
                    ));
                }
                if starters.is_empty() {
                    diags.push(Diagnostic::error(
                        "nodes",
                        "topology_requires_start",
                        "hierarchical flow requires at least one node with start = true",
                    ));
                }
                if let Some(&(_, coord)) = nodes.get(self.coordinator.as_str()) {
                    let has_two_hops = coord.publishes.iter().any(|t1| {
                        topic_consumers.get(t1.as_str()).is_some_and(|mids| {
                            mids.iter().any(|&mid| {
                                mid != coord.id.as_str()
                                    && nodes.get(mid).is_some_and(|(_, mn)| {
                                        mn.publishes.iter().any(|t2| {
                                            t2 != t1
                                                && topic_consumers.get(t2.as_str()).is_some_and(
                                                    |leaves| {
                                                        leaves.iter().any(|&l| {
                                                            l != mid && l != coord.id.as_str()
                                                        })
                                                    },
                                                )
                                        })
                                    })
                            })
                        })
                    });
                    if self.nodes.len() >= 3 && self.topics.len() >= 2 && !has_two_hops {
                        diags.push(Diagnostic::error(
                            "kind",
                            "hierarchical_missing_depth",
                            "hierarchical flow requires a 2-tier topic chain from coordinator through an intermediate manager to a specialist",
                        ));
                    }
                }
            }
            FlowKind::Blackboard => {
                if self.topics.is_empty() {
                    diags.push(Diagnostic::error(
                        "topics",
                        "topology_requires_topics",
                        "blackboard flow requires at least one shared board topic",
                    ));
                }
                if starters.is_empty() {
                    diags.push(Diagnostic::error(
                        "nodes",
                        "topology_requires_start",
                        "blackboard flow requires at least one node with start = true",
                    ));
                }
                let has_shared_board = topic_publishers.values().any(|pubs| pubs.len() >= 2)
                    || self
                        .nodes
                        .iter()
                        .any(|n| n.effective_replicas() >= 2 && !n.publishes.is_empty());
                if !self.topics.is_empty() && !has_shared_board {
                    diags.push(Diagnostic::error(
                        "topics",
                        "blackboard_requires_shared_topic",
                        "blackboard flow requires a shared topic with at least 2 publishing contributors",
                    ));
                }
            }
            FlowKind::Market => {
                if self.topics.len() < 2 {
                    diags.push(Diagnostic::error(
                        "topics",
                        "market_requires_topics",
                        "market flow requires at least 2 topics (e.g. ask/rfp and bids/awards)",
                    ));
                }
                if starters.is_empty() {
                    diags.push(Diagnostic::error(
                        "nodes",
                        "topology_requires_start",
                        "market flow requires at least one node with start = true",
                    ));
                }
                let total_instances: u32 = self.nodes.iter().map(Node::effective_replicas).sum();
                if total_instances < 3 {
                    diags.push(Diagnostic::error(
                        "nodes",
                        "market_requires_bidders",
                        "market flow requires a requester/market-maker plus at least 2 competing bidder instances",
                    ));
                }
            }
        }
    }

    /// Return the first structural error. Use diagnostics() for all field paths.
    pub fn validate(&self) -> Result<(), String> {
        if let Some(first_err) = self.diagnostics().into_iter().find(Diagnostic::is_error) {
            return Err(first_err.message);
        }
        Ok(())
    }
}
