//! Shared flow documents. Reading, checking and writing a graph are pure
//! operations. No role resolution, command strings or execution authority.
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub const VERSION: u32 = 1;
pub const MAX_DOCUMENT_BYTES: usize = 1024 * 1024;
pub const MAX_NODES: usize = 128;
pub const MAX_EDGES: usize = 512;

#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Flow {
    pub version: u32,
    pub coordinator: String,
    pub nodes: Vec<Node>,
    pub edges: Vec<Edge>,
}

#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Node {
    pub id: String,
    pub role: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inputs: Vec<Input>,
    pub output: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<Position>,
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

impl Flow {
    pub fn from_json(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() > MAX_DOCUMENT_BYTES {
            return Err("flow exceeds 1 MiB".into());
        }
        let flow: Self = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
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

    /// All inputs are mandatory. Each edge represents one distinct producer
    /// for the target, matching the execution writer's dependency identity.
    pub fn validate(&self) -> Result<(), String> {
        if self.version != VERSION {
            return Err(format!("unsupported flow version {}", self.version));
        }
        if self.nodes.len() > MAX_NODES {
            return Err(format!("flow exceeds maximum of {MAX_NODES} nodes"));
        }
        if self.edges.len() > MAX_EDGES {
            return Err(format!("flow exceeds maximum of {MAX_EDGES} edges"));
        }
        let mut nodes = BTreeMap::new();
        let mut ports = BTreeMap::new();
        let mut degree = BTreeMap::new();
        for n in &self.nodes {
            let id = n.id.as_str();
            if !name(id) || !name(&n.role) || !format_id(&n.output) {
                return Err(format!("invalid id, role or output on node {id:?}"));
            }
            if nodes.insert(id, n).is_some() {
                return Err(format!("duplicate node {id}"));
            }
            degree.insert(id, n.inputs.len());
            for port in &n.inputs {
                if !name(&port.name) || !format_id(&port.format) {
                    return Err(format!("invalid input {id}.{:?}", port.name));
                }
                if ports
                    .insert((id, port.name.as_str()), &port.format)
                    .is_some()
                {
                    return Err(format!("duplicate input {id}.{}", port.name));
                }
            }
        }
        if !nodes.contains_key(self.coordinator.as_str()) {
            return Err(format!("unknown coordinator {:?}", self.coordinator));
        }
        let mut outgoing = BTreeMap::<&str, BTreeSet<&str>>::new();
        let mut neighbors = BTreeMap::<&str, BTreeSet<&str>>::new();
        for edge in &self.edges {
            let (src, dst) = (edge.from.as_str(), edge.to.as_str());
            let source = nodes
                .get(src)
                .ok_or_else(|| format!("unknown producer {src:?}"))?;
            if !nodes.contains_key(dst) {
                return Err(format!("unknown consumer {dst:?}"));
            }
            let required = ports.remove(&(dst, edge.input.as_str())).ok_or_else(|| {
                format!("unknown or already connected input {dst}.{:?}", edge.input)
            })?;
            if required != &source.output {
                return Err(format!(
                    "incompatible format from {src} to {dst}.{}",
                    edge.input
                ));
            }
            if !outgoing.entry(src).or_default().insert(dst) {
                return Err(format!("duplicate dependency {src} -> {dst}"));
            }
            neighbors.entry(src).or_default().insert(dst);
            neighbors.entry(dst).or_default().insert(src);
        }
        if let Some(((node, input), _)) = ports.first_key_value() {
            return Err(format!("missing producer for {node}.{input}"));
        }
        let mut visited = BTreeSet::from([self.coordinator.as_str()]);
        let mut stack = vec![self.coordinator.as_str()];
        while let Some(node) = stack.pop() {
            for &next in neighbors.get(node).into_iter().flatten() {
                if visited.insert(next) {
                    stack.push(next);
                }
            }
        }
        if let Some(&disconnected) = nodes.keys().find(|id| !visited.contains(*id)) {
            return Err(format!(
                "node {disconnected} is disconnected from coordinator {}",
                self.coordinator
            ));
        }
        // Iterative traversal also handles deeply nested imported flows.
        let mut ready: Vec<_> = degree
            .iter()
            .filter_map(|(&k, &n)| (n == 0).then_some(k))
            .collect();
        while let Some(node) = ready.pop() {
            for &target in outgoing.get(node).into_iter().flatten() {
                let left = degree.get_mut(target).expect("checked target");
                *left -= 1;
                if *left == 0 {
                    ready.push(target);
                }
            }
        }
        if let Some((id, _)) = degree.into_iter().find(|(_, n)| *n != 0) {
            return Err(format!("dependency cycle blocks {id}"));
        }
        Ok(())
    }
}
