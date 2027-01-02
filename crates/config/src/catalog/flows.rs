use super::{Catalog, Proposal, check_root, error, precedence, templates::starters};
use crate::{patterns, validate_slug};
use poimen_domain::flow::{Diagnostic, Flow, MAX_DOCUMENT_BYTES, Relation};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// Resolve a typed pattern reference (`@slug`, bare `slug`, or explicit `.toml`/`.json` path)
/// using the single `project > user > built-in` resolution shared by CLI, TUI, `plan`, and `start`.
pub fn load_reference_at(root: &Path, cwd: &Path, file: &str) -> Result<Flow, String> {
    let resolved = patterns::resolve_pattern(root, cwd, file)?;
    if resolved.layers.is_empty() {
        // Direct file path: validate syntax/domain now (caller runs config validation).
        return Ok(resolved.flow);
    }
    let catalog = Catalog::open(root, cwd, false)?;
    catalog.describe(&resolved.flow)?;
    Ok(resolved.flow)
}

/// Resolve a typed pattern reference relative to the current user config root and working directory.
pub fn load_reference(file: &str) -> Result<Flow, String> {
    let root = crate::config_root(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
    .map_err(error)?;
    let cwd = std::env::current_dir().map_err(error)?;
    load_reference_at(&root, &cwd, file)
}

impl Catalog<'_> {
    fn pattern_dirs(&self) -> [(&'static str, PathBuf); 2] {
        [
            ("project", self.cwd.join(".poimen/patterns")),
            ("user", self.root.join("poimen/patterns")),
        ]
    }

    fn layers(&self, name: &str) -> Result<Vec<&'static str>, String> {
        Ok(patterns::pattern_layers(self.root, self.cwd, name)?
            .into_iter()
            .map(|(tier, _)| tier.as_str())
            .collect())
    }

    pub(super) fn flow(&self, name: &str) -> Result<(Flow, Vec<&'static str>), String> {
        let resolved = patterns::resolve_pattern(self.root, self.cwd, &format!("@{name}"))?;
        let layers = resolved.layers.into_iter().map(|t| t.as_str()).collect();
        Ok((resolved.flow, layers))
    }

    pub(super) fn pattern_list(&self) -> Result<Vec<String>, String> {
        let mut names: BTreeSet<_> = starters().keys().map(|s| s.to_string()).collect();
        let mut invalid = Vec::new();
        for (_, dir) in self.pattern_dirs() {
            if check_root(&dir).map_err(error)? {
                for file in std::fs::read_dir(dir).map_err(error)? {
                    let path = file.map_err(error)?.path();
                    if matches!(
                        path.extension().and_then(|ext| ext.to_str()),
                        Some("toml" | "json")
                    ) && let Some(n) = path.file_stem().and_then(|n| n.to_str())
                    {
                        if validate_slug(n).is_ok() {
                            names.insert(n.to_string());
                        } else {
                            invalid.push(
                                path.file_name()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or(n)
                                    .to_string(),
                            );
                        }
                    }
                }
            }
        }
        let mut lines: Vec<_> = self
            .cfg
            .patterns
            .keys()
            .map(|s| format!("{s}  ordered"))
            .collect();
        for n in names {
            lines.push(format!("@{n}  {}", self.layers(&n)?.join(" > ")));
        }
        invalid.sort();
        invalid.dedup();
        for n in invalid {
            lines.push(format!("! ignored non-slug pattern file {n}"));
        }
        Ok(lines)
    }

    pub(super) fn describe(&self, graph: &Flow) -> Result<Vec<String>, String> {
        let diags = patterns::validate_flow_with_config(graph, &self.cfg);
        if let Some(first_err) = diags.into_iter().find(Diagnostic::is_error) {
            return Err(first_err.message);
        }
        let mut lines = vec![format!(
            "Coordinator  {} (v{} {})",
            graph.coordinator,
            graph.version,
            graph.effective_kind().as_str()
        )];
        if let Some(desc) = &graph.description {
            lines.push(format!("Description  {desc}"));
        }
        if let Some(summary) = &graph.summary {
            lines.push(format!("Summary  {summary}"));
        }
        for topic in &graph.topics {
            let cap = topic
                .max_messages
                .map(|m| format!(" max={m}"))
                .unwrap_or_default();
            lines.push(format!(
                "Topic  {} (partitions={}{cap})",
                topic.name, topic.partitions
            ));
        }
        let mut sources: BTreeMap<_, _> = graph
            .edges
            .iter()
            .map(|e| ((&e.to, &e.input), &e.from))
            .collect();
        for relation in &graph.relations {
            if let Relation::Delegates(c) | Relation::Feeds(c) = relation {
                sources.insert((&c.to, &c.input), &c.from);
            }
        }
        for node in &graph.nodes {
            let role = self.role(&node.role)?;
            let mut tags = Vec::new();
            if node.start {
                tags.push("start".to_string());
            }
            if node.effective_replicas() > 1 {
                tags.push(format!(
                    "replicas={} group={}",
                    node.effective_replicas(),
                    node.effective_consumer_group()
                ));
            }
            if let Some(v) = &node.vendor {
                tags.push(format!("vendor={v}"));
            }
            if let Some(m) = &node.model {
                tags.push(format!("model={m}"));
            }
            let suffix = if tags.is_empty() {
                String::new()
            } else {
                format!(" {{{}}}", tags.join(" "))
            };
            lines.push(format!(
                "{}  {} ({}) -> {} [attempts<={} timeout<={}s]{suffix}",
                node.id,
                role.name,
                role.permission_ceiling.as_str(),
                node.output,
                graph.effective_max_attempts(node),
                graph.effective_timeout_secs(node),
            ));
            for input in &node.inputs {
                lines.push(format!(
                    "  {} ({}) <- {}",
                    input.name,
                    input.format,
                    sources[&(&node.id, &input.name)]
                ));
            }
            if !node.consumes.is_empty() {
                lines.push(format!("  consumes: {}", node.consumes.join(", ")));
            }
            if !node.publishes.is_empty() {
                lines.push(format!("  publishes: {}", node.publishes.join(", ")));
            }
        }
        Ok(lines)
    }

    pub(super) fn flow_edit(&self, name: &str, graph: Flow) -> Result<Proposal, String> {
        let layers = self.layers(name)?;
        let mut lines = vec![precedence(name, &layers, self.scope())];
        lines.extend(self.describe(&graph)?);
        let path = self.base().join("patterns").join(format!("{name}.toml"));
        let content = toml::to_string_pretty(&graph).map_err(error)?;
        if content.len() > MAX_DOCUMENT_BYTES {
            return Err("pattern exceeds 1 MiB".into());
        }
        Ok(Proposal {
            names: vec![name.into()],
            repeats: !layers.is_empty(),
            path,
            content,
            lines,
        })
    }
}
