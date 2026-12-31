//! Portable v3 scheduling rules. Compiling and inspecting these types is side-effect free.
use super::*;

#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Note {
    pub id: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<Position>,
}

#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Join {
    All {},
    Selected { input: String },
}

#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Relation {
    Delegates(Connection),
    Feeds(Connection),
    Reports {
        from: String,
        to: String,
        output: String,
    },
    Consults {
        from: String,
        to: String,
        request_output: String,
        reply_output: String,
        max_iterations: u32,
        timeout_secs: u64,
    },
}

#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Connection {
    pub from: String,
    pub output: String,
    pub to: String,
    pub input: String,
}

impl Relation {
    fn endpoints(&self) -> (&str, &str) {
        match self {
            Self::Delegates(c) | Self::Feeds(c) => (&c.from, &c.to),
            Self::Reports { from, to, .. } | Self::Consults { from, to, .. } => (from, to),
        }
    }
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryEvent {
    TaskAssigned,
    OutputAccepted,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Channel {
    Message,
    Artifact,
    Structured,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct OutputPort {
    pub node: String,
    pub port: String,
    pub format: String,
    pub channel: Channel,
}

impl Node {
    fn output_port(&self, port: &str) -> Option<OutputPort> {
        let format = if port == "result" {
            &self.output
        } else {
            &self.outputs.iter().find(|p| p.name == port)?.format
        };
        let channel = match format.as_str() {
            "file" | "diff" | "pr" | "issue" => Channel::Artifact,
            "text" | "markdown" => Channel::Message,
            _ => Channel::Structured,
        };
        Some(OutputPort {
            node: self.id.clone(),
            port: port.into(),
            format: format.clone(),
            channel,
        })
    }

    fn requires_input(&self, name: &str) -> bool {
        match &self.join {
            Some(Join::Selected { input }) => input == name,
            _ => true,
        }
    }
}

/// The scheduler records deliveries only after matching the run, target, port and producer.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct Delivery {
    pub event: DeliveryEvent,
    pub source: OutputPort,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Activation {
    RunStarted,
    Inputs(BTreeMap<String, Delivery>),
}

/// Facts the runtime can observe for a node in an explicitly started run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelationshipEvent {
    RunStarted,
    InputDelivered,
    ChildReported,
    ConsultationReplied,
}

impl Activation {
    /// Evaluate for a dormant node. Reports and replies never (re)activate an agent.
    pub fn eligible(
        &self,
        event: RelationshipEvent,
        received: &BTreeMap<String, Delivery>,
    ) -> bool {
        match (self, event) {
            (Self::RunStarted, RelationshipEvent::RunStarted) => true,
            (Self::Inputs(required), RelationshipEvent::InputDelivered) => required
                .iter()
                .all(|(port, rule)| received.get(port) == Some(rule)),
            _ => false,
        }
    }
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct Consultation {
    pub request: OutputPort,
    pub reply: OutputPort,
    pub max_iterations: u32,
    pub timeout_secs: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConsultationStop {
    IterationLimit,
}

impl Consultation {
    /// `used` is the persisted number of requests issued on this directed channel in this run.
    pub fn next_iteration(&self, used: u32) -> Result<u32, ConsultationStop> {
        if used >= self.max_iterations {
            Err(ConsultationStop::IterationLimit)
        } else {
            Ok(used + 1)
        }
    }
}

/// Reports and correlated consultation turns cannot satisfy any activation input.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct RelationshipPlan {
    pub activation: BTreeMap<String, Activation>,
    /// Child ID to owner and typed result returned on completion.
    pub reports: BTreeMap<String, CompletionReport>,
    pub consultations: Vec<Consultation>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct CompletionReport {
    pub owner: String,
    pub result: OutputPort,
}

impl Flow {
    pub(super) fn valid_port_format(&self, format: &str) -> bool {
        if self.version != VERSION_V3 {
            return format_id(format);
        }
        matches!(
            format,
            "text" | "markdown" | "file" | "diff" | "pr" | "issue" | "json" | "table/v1"
        ) || (format.len() <= 128 && format.strip_prefix("json:").is_some_and(format_id))
    }

    /// Gate callers which implement only earlier executable semantics, before plan/launch.
    pub fn require_supported_version(&self, maximum: u32) -> Result<(), String> {
        if (VERSION..=maximum.min(VERSION_V3)).contains(&self.version) {
            Ok(())
        } else {
            Err(format!(
                "unsupported flow version {} for this executor (maximum {maximum})",
                self.version
            ))
        }
    }

    pub fn compile_relationships(&self) -> Result<RelationshipPlan, String> {
        self.validate()?;
        if self.version != VERSION_V3 {
            return Err("relationship compilation requires flow version 3".into());
        }
        let nodes: BTreeMap<_, _> = self.nodes.iter().map(|n| (n.id.as_str(), n)).collect();
        let mut activation = BTreeMap::new();
        let mut reports = BTreeMap::new();
        let mut consultations = Vec::new();
        for node in &self.nodes {
            let rule = if node.id == self.coordinator {
                Activation::RunStarted
            } else {
                Activation::Inputs(BTreeMap::new())
            };
            activation.insert(node.id.clone(), rule);
        }
        for relation in &self.relations {
            match relation {
                Relation::Delegates(c) | Relation::Feeds(c) => {
                    let event = if matches!(relation, Relation::Delegates(_)) {
                        reports
                            .entry(c.to.clone())
                            .or_insert_with(|| CompletionReport {
                                owner: c.from.clone(),
                                result: nodes[c.to.as_str()].output_port("result").unwrap(),
                            });
                        DeliveryEvent::TaskAssigned
                    } else {
                        DeliveryEvent::OutputAccepted
                    };
                    if nodes[c.to.as_str()].requires_input(&c.input)
                        && let Some(Activation::Inputs(ports)) = activation.get_mut(&c.to)
                    {
                        ports.insert(
                            c.input.clone(),
                            Delivery {
                                event,
                                source: nodes[c.from.as_str()].output_port(&c.output).unwrap(),
                            },
                        );
                    }
                }
                Relation::Reports { from, to, output } => {
                    reports.insert(
                        from.clone(),
                        CompletionReport {
                            owner: to.clone(),
                            result: nodes[from.as_str()].output_port(output).unwrap(),
                        },
                    );
                }
                Relation::Consults {
                    from,
                    to,
                    request_output,
                    reply_output,
                    max_iterations,
                    timeout_secs,
                } => {
                    consultations.push(Consultation {
                        request: nodes[from.as_str()].output_port(request_output).unwrap(),
                        reply: nodes[to.as_str()].output_port(reply_output).unwrap(),
                        max_iterations: *max_iterations,
                        timeout_secs: *timeout_secs,
                    });
                }
            }
        }
        consultations.sort();
        Ok(RelationshipPlan {
            activation,
            reports,
            consultations,
        })
    }

    pub(super) fn validate_relations<'a>(
        &'a self,
        diags: &mut Vec<Diagnostic>,
        nodes: &BTreeMap<&'a str, (usize, &'a Node)>,
    ) {
        let mut error = |path: String, code: &str, message: String| {
            diags.push(Diagnostic::error(path, code, message))
        };
        for (field, present) in [
            ("edges", !self.edges.is_empty()),
            ("topics", !self.topics.is_empty()),
            ("kind", self.effective_kind() != FlowKind::Dag),
        ] {
            if present {
                error(
                    field.into(),
                    "mixed_execution_models",
                    format!("legacy {field} routing requires a v1/v2 document"),
                );
            }
        }
        if self.relations.len() > MAX_EDGES {
            error(
                "relations".into(),
                "graph_limit",
                format!("v3 allows up to {MAX_EDGES} relations"),
            );
            return;
        }
        if self.nodes.len() + self.notes.len() > MAX_NODES {
            error(
                "notes".into(),
                "graph_limit",
                format!("v3 allows up to {MAX_NODES} agents and notes combined"),
            );
            return;
        }
        let mut ids: BTreeSet<_> = nodes.keys().copied().collect();
        for (i, note) in self.notes.iter().enumerate() {
            if !name(&note.id) || !ids.insert(&note.id) {
                error(
                    format!("notes[{i}].id"),
                    "invalid_note_id",
                    format!("invalid or duplicate note ID {}", note.id),
                );
            }
            if !valid_text_block(&note.text, MAX_GUIDE_FIELD_BYTES, true) {
                error(
                    format!("notes[{i}].text"),
                    "invalid_note_text",
                    format!(
                        "note text must be 1..={MAX_GUIDE_FIELD_BYTES} bytes of printable text"
                    ),
                );
            }
        }
        for (i, node) in self.nodes.iter().enumerate() {
            let path = format!("nodes[{i}]");
            if (node.start && node.id != self.coordinator)
                || node.replicas.is_some()
                || node.consumer_group.is_some()
                || !node.consumes.is_empty()
                || !node.publishes.is_empty()
            {
                error(
                    path.clone(),
                    "mixed_execution_models",
                    format!(
                        "{} uses v2 worker activation in a v3 relationship graph",
                        node.id
                    ),
                );
            }
            let mut ports = BTreeSet::from(["result"]);
            for (j, port) in node.outputs.iter().enumerate() {
                if !name(&port.name)
                    || !ports.insert(&port.name)
                    || !self.valid_port_format(&port.format)
                {
                    error(
                        format!("{path}.outputs[{j}]"),
                        "invalid_output_port",
                        format!("invalid or duplicate output {}.{}", node.id, port.name),
                    );
                }
            }
            if let Some(Join::Selected { input }) = &node.join
                && (node.inputs.len() < 2 || !node.inputs.iter().any(|p| p.name == *input))
            {
                error(
                    format!("{path}.join"),
                    "invalid_join",
                    format!(
                        "{} must select one of at least two declared inputs",
                        node.id
                    ),
                );
            }
            if node.id == self.coordinator && !node.inputs.is_empty() {
                error(
                    format!("{path}.inputs"),
                    "invalid_root",
                    "the coordinator starts on the run-start event and cannot wait on input".into(),
                );
            }
        }

        let mut owners = BTreeMap::new();
        let mut reports = BTreeMap::new();
        let mut channels = BTreeSet::new();
        let mut producers = BTreeMap::new();
        let mut upstream = BTreeMap::<&str, BTreeSet<&str>>::new();
        for (i, relation) in self.relations.iter().enumerate() {
            let path = format!("relations[{i}]");
            let (from, to) = relation.endpoints();
            for (field, id) in [("from", from), ("to", to)] {
                if !nodes.contains_key(id) {
                    error(
                        format!("{path}.{field}"),
                        "unknown_agent",
                        format!("unknown executable node {id}"),
                    );
                }
            }
            let (Some((_, source)), Some((_, target))) = (nodes.get(from), nodes.get(to)) else {
                continue;
            };
            if from == to {
                error(
                    path.clone(),
                    "self_relation",
                    format!("{from} cannot connect to itself"),
                );
            }
            match relation {
                Relation::Delegates(c) | Relation::Feeds(c) => {
                    if matches!(relation, Relation::Delegates(_)) {
                        if owners.insert(to, from).is_some() {
                            error(
                                format!("{path}.to"),
                                "multiple_owners",
                                format!("multiple delegations to {to}"),
                            );
                        }
                        if !target.requires_input(&c.input) {
                            error(
                                format!("{path}.input"),
                                "invalid_join",
                                format!("{} cannot skip its owner's assignment", to),
                            );
                        }
                    }
                    let output = source.output_port(&c.output);
                    if output.is_none() {
                        error(
                            format!("{path}.output"),
                            "unknown_output",
                            format!("unknown output {from}.{}", c.output),
                        );
                    }
                    if let Some(port) = target.inputs.iter().find(|p| p.name == c.input) {
                        if output.is_some_and(|p| p.format != port.format) {
                            error(
                                format!("{path}.input"),
                                "incompatible_format",
                                format!(
                                    "{from}.{} cannot supply {to}.{} ({})",
                                    c.output, c.input, port.format
                                ),
                            );
                        }
                    } else {
                        error(
                            format!("{path}.input"),
                            "unknown_input",
                            format!("unknown input {to}.{}", c.input),
                        );
                    }
                    if producers.insert((to, c.input.as_str()), from).is_some() {
                        error(
                            format!("{path}.input"),
                            "duplicate_producer",
                            format!("{to}.{} already has a producer", c.input),
                        );
                    }
                    upstream.entry(to).or_default().insert(from);
                }
                Relation::Reports { output, .. } => {
                    if reports.insert(from, (to, i)).is_some() {
                        error(
                            path.clone(),
                            "duplicate_report",
                            format!("{from} has multiple report routes"),
                        );
                    }
                    if source.output_port(output).is_none() {
                        error(
                            format!("{path}.output"),
                            "unknown_output",
                            format!("unknown report port {from}.{output}"),
                        );
                    }
                }
                Relation::Consults {
                    request_output,
                    reply_output,
                    max_iterations,
                    timeout_secs,
                    ..
                } => {
                    if !channels.insert((from, to)) {
                        error(
                            path.clone(),
                            "duplicate_consultation",
                            format!("duplicate consultation channel {from} to {to}"),
                        );
                    }
                    for (field, node, port) in [
                        ("request_output", source, request_output),
                        ("reply_output", target, reply_output),
                    ] {
                        if node.output_port(port).is_none() {
                            error(
                                format!("{path}.{field}"),
                                "unknown_output",
                                format!("unknown consultation port {}.{port}", node.id),
                            );
                        }
                    }
                    if !(1..=MAX_CONSULT_ITERATIONS).contains(max_iterations) {
                        error(
                            format!("{path}.max_iterations"),
                            "invalid_consult_limit",
                            format!("max_iterations must be 1..={MAX_CONSULT_ITERATIONS}"),
                        );
                    }
                    if !(MIN_NODE_TIMEOUT_SECS..=MAX_NODE_TIMEOUT_SECS).contains(timeout_secs) {
                        error(
                            format!("{path}.timeout_secs"),
                            "invalid_timeout_secs",
                            format!(
                                "consultation timeout_secs must be 1..={MAX_NODE_TIMEOUT_SECS}"
                            ),
                        );
                    }
                }
            }
        }
        for (child, (parent, i)) in reports {
            if owners.get(child) != Some(&parent) {
                error(
                    format!("relations[{i}].to"),
                    "invalid_report_owner",
                    format!("{child} can report only to its delegating owner"),
                );
            }
        }
        for (i, node) in self.nodes.iter().enumerate() {
            for (j, port) in node.inputs.iter().enumerate() {
                if !producers.contains_key(&(node.id.as_str(), port.name.as_str())) {
                    error(
                        format!("nodes[{i}].inputs[{j}]"),
                        "missing_producer",
                        format!("missing producer for {}.{}", node.id, port.name),
                    );
                }
            }
        }
        // Kahn elimination over every declared dependency, including inactive alternatives.
        let mut visited = BTreeSet::new();
        let mut reachable = BTreeSet::from([self.coordinator.as_str()]);
        loop {
            let before = visited.len();
            for (&id, &(_, node)) in nodes {
                if visited.contains(id)
                    || upstream
                        .get(id)
                        .is_some_and(|parents| !parents.is_subset(&visited))
                {
                    continue;
                }
                visited.insert(id);
                if !node.inputs.is_empty()
                    && node
                        .inputs
                        .iter()
                        .filter(|p| node.requires_input(&p.name))
                        .all(|p| {
                            producers
                                .get(&(id, p.name.as_str()))
                                .is_some_and(|parent| reachable.contains(parent))
                        })
                {
                    reachable.insert(id);
                }
            }
            if before == visited.len() {
                break;
            }
        }
        for (&id, &(i, _)) in nodes {
            if !visited.contains(id) {
                error(
                    format!("nodes[{i}]"),
                    "dependency_cycle",
                    format!("dependency cycle blocks {id}"),
                );
            } else if !reachable.contains(id) {
                error(
                    format!("nodes[{i}]"),
                    "unreachable_required_node",
                    format!(
                        "required agent {id} cannot be activated from {}",
                        self.coordinator
                    ),
                );
            }
        }
    }
}

pub const MAX_CONSULT_ITERATIONS: u32 = 32;
