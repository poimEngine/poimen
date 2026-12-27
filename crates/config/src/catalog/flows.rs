use super::{Catalog, Proposal, check_root, error, precedence, templates::starters};
use crate::{patterns, validate_slug};
use poimen_domain::{
    bus::Requirement,
    flow::{Flow, MAX_DOCUMENT_BYTES},
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// A bare @slug is a local reference. Explicit paths such as ./@team.toml
/// and files ending in .json or .toml retain their original semantics.
pub fn load_reference(file: &str) -> Result<Flow, String> {
    if let Some(name) = file.strip_prefix('@').filter(|s| validate_slug(s).is_ok()) {
        let root = crate::config_root(
            std::env::var_os("XDG_CONFIG_HOME").as_deref(),
            std::env::var_os("HOME").as_deref(),
        )
        .map_err(error)?;
        let cwd = std::env::current_dir().map_err(error)?;
        let catalog = Catalog::open(&root, &cwd, false)?;
        let (graph, _) = catalog.flow(name)?;
        catalog.describe(&graph)?;
        Ok(graph)
    } else {
        patterns::load(Path::new(file))
    }
}

impl Catalog<'_> {
    fn pattern_dirs(&self) -> [(&'static str, PathBuf); 2] {
        [
            ("project", self.cwd.join(".poimen/patterns")),
            ("user", self.root.join("poimen/patterns")),
        ]
    }

    fn layers(&self, name: &str) -> Result<Vec<&'static str>, String> {
        validate_slug(name)?;
        let mut layers = Vec::new();
        for (tier, dir) in self.pattern_dirs() {
            if check_root(&dir).map_err(error)? {
                match std::fs::symlink_metadata(dir.join(format!("{name}.toml"))) {
                    Ok(m) if m.is_file() => layers.push(tier),
                    Ok(_) => return Err(format!("expected regular pattern {name}")),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                    Err(e) => return Err(error(e)),
                }
            }
        }
        if starters().contains_key(name) {
            layers.push("built-in");
        }
        Ok(layers)
    }

    pub(super) fn flow(&self, name: &str) -> Result<(Flow, Vec<&'static str>), String> {
        let layers = self.layers(name)?;
        for (tier, dir) in self.pattern_dirs() {
            if layers.first() == Some(&tier) {
                return Ok((patterns::load(&dir.join(format!("{name}.toml")))?, layers));
            }
        }
        let flow = starters()
            .get(name)
            .cloned()
            .ok_or_else(|| format!("unknown typed pattern @{name}"))?;
        Ok((flow, layers))
    }

    pub(super) fn pattern_list(&self) -> Result<Vec<String>, String> {
        let mut names: BTreeSet<_> = starters().keys().map(|s| s.to_string()).collect();
        let mut invalid = Vec::new();
        for (_, dir) in self.pattern_dirs() {
            if check_root(&dir).map_err(error)? {
                for file in std::fs::read_dir(dir).map_err(error)? {
                    let path = file.map_err(error)?.path();
                    if path.extension().is_some_and(|ext| ext == "toml")
                        && let Some(n) = path.file_stem().and_then(|n| n.to_str())
                    {
                        if validate_slug(n).is_ok() {
                            names.insert(n.to_string());
                        } else {
                            invalid.push(n.to_string());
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
            lines.push(format!("! ignored non-slug pattern file {n}.toml"));
        }
        Ok(lines)
    }

    pub(super) fn describe(&self, graph: &Flow) -> Result<Vec<String>, String> {
        graph.validate()?;
        let mut lines = vec![format!("Coordinator  {}", graph.coordinator)];
        if let Some(desc) = &graph.description {
            lines.push(format!("Description  {desc}"));
        }
        let sources: BTreeMap<_, _> = graph
            .edges
            .iter()
            .map(|e| ((&e.to, &e.input), &e.from))
            .collect();
        for node in &graph.nodes {
            let role = self.role(&node.role)?;
            if let Some(declared) = node.max_permission_ceiling.as_deref()
                && let Some(ceiling) = crate::PermissionCeiling::parse_str(declared)
                && role.ceiling() > ceiling
            {
                return Err(format!(
                    "node '{}' assigns role '{}' ({}) exceeding max_permission_ceiling '{}'",
                    node.id,
                    role.name,
                    role.ceiling().as_str(),
                    ceiling.as_str()
                ));
            }
            if !(Requirement {
                format: &node.output,
                input_revision: "preview",
            })
            .valid()
            {
                return Err(format!("unsupported evidence format {}", node.output));
            }
            lines.push(format!(
                "{}  {} ({}) -> {} [attempts<={} timeout<={}s]",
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
