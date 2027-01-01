//! Standalone typed flow documents (v1, v2 and v3), unified resolution (`project > user > built-in`),
//! config-aware diagnostics, ceiling checks, explicit scoped save/delete, and proposal validation.
//! Existing `[patterns]` templates keep their ordered launch semantics.
use crate::catalog::builtin_typed_templates;
use crate::load::{read_limited, write_private};
use crate::skills::check_root;
use crate::{Config, PermissionCeiling, validate_slug};
use poimen_domain::{
    bus::Requirement,
    flow::{
        Diagnostic, Flow, FlowKind, MAX_DOCUMENT_BYTES, Node, Relation, RelationshipPlan,
        TopicSpec, VERSION_V2, VERSION_V3,
    },
};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

/// Resolution tier for typed patterns, ordered from highest to lowest precedence.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum PatternTier {
    Project,
    User,
    Builtin,
}

impl PatternTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::User => "user",
            Self::Builtin => "built-in",
        }
    }
}

/// Explicit writable persistence scope (`--project` or `--user`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum PatternScope {
    Project,
    User,
}

impl PatternScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::User => "user",
        }
    }

    pub fn dir(self, config_root: &Path, cwd: &Path) -> PathBuf {
        match self {
            Self::Project => cwd.join(".poimen/patterns"),
            Self::User => config_root.join("poimen/patterns"),
        }
    }
}

/// One typed pattern resolved through the single `project > user > built-in` hierarchy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedPattern {
    pub name: String,
    pub tier: PatternTier,
    pub layers: Vec<PatternTier>,
    pub path: Option<PathBuf>,
    pub flow: Flow,
}

/// Lightweight resolution metadata returned even when a flow has validation diagnostics.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedPatternMeta {
    pub name: String,
    pub tier: Option<PatternTier>,
    pub layers: Vec<PatternTier>,
    pub path: Option<PathBuf>,
}

pub fn parse_json(bytes: &[u8]) -> Result<Flow, String> {
    Flow::from_json(bytes)
}

pub fn parse_json_unchecked(bytes: &[u8]) -> Result<Flow, String> {
    Flow::from_json_unchecked(bytes)
}

pub fn parse_toml_unchecked(source: &str) -> Result<Flow, String> {
    if source.len() > MAX_DOCUMENT_BYTES {
        return Err("flow exceeds 1 MiB".into());
    }
    toml::from_str(source).map_err(|e| e.message().to_string())
}

pub fn parse_toml(source: &str) -> Result<Flow, String> {
    let flow = parse_toml_unchecked(source)?;
    flow.validate()?;
    Ok(flow)
}

/// Read an authoring document with the same file and size checks as the resolver.
pub fn read_pattern_source(path: &Path) -> Result<String, String> {
    read_limited(path, MAX_DOCUMENT_BYTES as u64, None)
        .map_err(|e| format!("{}: {e}", path.display()))
}

pub fn load_unchecked(path: &Path) -> Result<Flow, String> {
    let source = read_pattern_source(path)?;
    match path.extension().and_then(|ext| ext.to_str()) {
        Some("json") => parse_json_unchecked(source.as_bytes()),
        Some("toml") => parse_toml_unchecked(&source),
        _ => Err("expected a .json or .toml flow".into()),
    }
}

pub fn load(path: &Path) -> Result<Flow, String> {
    let flow = load_unchecked(path)?;
    flow.validate()?;
    Ok(flow)
}

fn pattern_file_in_dir(dir: &Path, name: &str) -> Result<Option<PathBuf>, String> {
    if !check_root(dir).map_err(|e| e.to_string())? {
        return Ok(None);
    }
    for ext in ["toml", "json"] {
        let candidate = dir.join(format!("{name}.{ext}"));
        match fs::symlink_metadata(&candidate) {
            Ok(meta) if meta.is_file() => return Ok(Some(candidate)),
            Ok(_) => {
                return Err(format!(
                    "expected regular pattern file {}",
                    candidate.display()
                ));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(None)
}

/// Discover all layers (`project > user > built-in`) where `name` exists.
pub fn pattern_layers(
    config_root: &Path,
    cwd: &Path,
    name: &str,
) -> Result<Vec<(PatternTier, Option<PathBuf>)>, String> {
    validate_slug(name)?;
    let mut found = Vec::new();
    for (tier, scope) in [
        (PatternTier::Project, PatternScope::Project),
        (PatternTier::User, PatternScope::User),
    ] {
        let dir = scope.dir(config_root, cwd);
        if let Some(path) = pattern_file_in_dir(&dir, name)? {
            found.push((tier, Some(path)));
        }
    }
    if builtin_typed_templates().contains_key(name) {
        found.push((PatternTier::Builtin, None));
    }
    Ok(found)
}

/// Single shared resolution (`project > user > built-in`) for CLI, TUI, `plan`, and `start`.
///
/// Accepts:
/// - `@slug` or bare valid `slug` (resolved via `project > user > built-in`)
/// - Explicit file path (`./foo.toml`, `/abs/foo.json`, `foo.toml`, `foo.json`)
pub fn resolve_pattern_unchecked(
    config_root: &Path,
    cwd: &Path,
    reference: &str,
) -> Result<(ResolvedPatternMeta, Flow), String> {
    let explicit_slug = reference
        .strip_prefix('@')
        .filter(|s| validate_slug(s).is_ok());
    let bare_slug = if explicit_slug.is_none()
        && !reference.contains('/')
        && !reference.contains('\\')
        && !reference.ends_with(".toml")
        && !reference.ends_with(".json")
        && validate_slug(reference).is_ok()
    {
        Some(reference)
    } else {
        None
    };

    if let Some(slug) = explicit_slug.or(bare_slug) {
        let found = pattern_layers(config_root, cwd, slug)?;
        let Some((tier, path)) = found.first().cloned() else {
            return Err(format!("unknown typed pattern @{slug}"));
        };
        let layers = found.iter().map(|(t, _)| *t).collect();
        let flow = match &path {
            Some(p) => load_unchecked(p)?,
            None => builtin_typed_templates()
                .get(slug)
                .cloned()
                .ok_or_else(|| format!("unknown typed pattern @{slug}"))?,
        };
        return Ok((
            ResolvedPatternMeta {
                name: slug.to_string(),
                tier: Some(tier),
                layers,
                path,
            },
            flow,
        ));
    }

    let path = Path::new(reference);
    let flow = load_unchecked(path)?;
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(reference)
        .to_string();
    Ok((
        ResolvedPatternMeta {
            name: stem,
            tier: None,
            layers: Vec::new(),
            path: Some(path.to_path_buf()),
        },
        flow,
    ))
}

/// Resolve and validate a pattern reference via the single `project > user > built-in` resolver.
pub fn resolve_pattern(
    config_root: &Path,
    cwd: &Path,
    reference: &str,
) -> Result<ResolvedPattern, String> {
    let (meta, flow) = resolve_pattern_unchecked(config_root, cwd, reference)?;
    flow.validate()?;
    Ok(ResolvedPattern {
        name: meta.name,
        tier: meta.tier.unwrap_or(PatternTier::Project),
        layers: meta.layers,
        path: meta.path,
        flow,
    })
}

/// Only a genuinely absent typed pattern may fall through to the ordered-role launcher.
pub fn resolve_for_launch(
    root: &Path,
    cwd: &Path,
    name: &str,
) -> Result<Option<ResolvedPattern>, String> {
    if validate_slug(name).is_ok() && pattern_layers(root, cwd, name)?.is_empty() {
        return Ok(None);
    }
    resolve_pattern(root, cwd, name).map(Some)
}

/// List every typed pattern visible across `project > user > built-in`, returning the winning layer.
pub fn resolve_all_patterns(
    config_root: &Path,
    cwd: &Path,
) -> Result<Vec<ResolvedPattern>, String> {
    let mut slugs: BTreeSet<String> = builtin_typed_templates()
        .keys()
        .map(|s| (*s).to_string())
        .collect();
    for scope in [PatternScope::Project, PatternScope::User] {
        let dir = scope.dir(config_root, cwd);
        if check_root(&dir).map_err(|e| e.to_string())? {
            for entry in fs::read_dir(&dir).map_err(|e| e.to_string())? {
                let path = entry.map_err(|e| e.to_string())?.path();
                if matches!(
                    path.extension().and_then(|e| e.to_str()),
                    Some("toml" | "json")
                ) && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
                    && validate_slug(stem).is_ok()
                {
                    slugs.insert(stem.to_string());
                }
            }
        }
    }
    let mut out = Vec::with_capacity(slugs.len());
    for slug in slugs {
        let found = pattern_layers(config_root, cwd, &slug)?;
        let Some((tier, path)) = found.first().cloned() else {
            continue;
        };
        let layers = found.iter().map(|(t, _)| *t).collect();
        let flow = match &path {
            Some(p) => load(p)?,
            None => builtin_typed_templates()[slug.as_str()].clone(),
        };
        out.push(ResolvedPattern {
            name: slug,
            tier,
            layers,
            path,
            flow,
        });
    }
    Ok(out)
}

/// Save a validated Flow document explicitly to `--project` (`.poimen/patterns/<name>.toml`)
/// or `--user` (`~/.config/poimen/patterns/<name>.toml`).
pub fn save_pattern(
    config_root: &Path,
    cwd: &Path,
    scope: PatternScope,
    name: &str,
    flow: &Flow,
    overwrite: bool,
) -> Result<PathBuf, String> {
    save_pattern_text(
        config_root,
        cwd,
        scope,
        name,
        &preview_toml(flow)?,
        overwrite,
    )
}

/// Save validated authoring text verbatim, including comments and layout.
pub fn save_pattern_text(
    config_root: &Path,
    cwd: &Path,
    scope: PatternScope,
    name: &str,
    content: &str,
    overwrite: bool,
) -> Result<PathBuf, String> {
    validate_slug(name)?;
    parse_toml(content)?;
    let dir = scope.dir(config_root, cwd);
    check_root(&dir).map_err(|e| e.to_string())?;
    let path = dir.join(format!("{name}.toml"));
    if !overwrite && (path.exists() || dir.join(format!("{name}.json")).exists()) {
        return Err(format!(
            "pattern '{name}' already exists in {} scope (pass --force to overwrite)",
            scope.as_str()
        ));
    }
    write_private(&path, content.as_bytes(), overwrite).map_err(|e| e.to_string())?;
    Ok(path)
}

/// Delete a pattern file strictly from the requested `--project` or `--user` scope.
/// Never deletes built-in templates or the opposite scope.
pub fn delete_pattern(
    config_root: &Path,
    cwd: &Path,
    scope: PatternScope,
    name: &str,
) -> Result<PathBuf, String> {
    validate_slug(name)?;
    let dir = scope.dir(config_root, cwd);
    let Some(path) = pattern_file_in_dir(&dir, name)? else {
        let hint = if builtin_typed_templates().contains_key(name) {
            " (built-in patterns cannot be deleted)"
        } else {
            ""
        };
        return Err(format!(
            "pattern '{name}' does not exist in {} scope{hint}",
            scope.as_str()
        ));
    };
    fs::remove_file(&path).map_err(|e| e.to_string())?;
    Ok(path)
}

/// Create a valid starter Flow v2 skeleton for `poimen pattern new --kind <KIND>`.
pub fn starter_flow_for_kind(kind: FlowKind, description: Option<String>) -> Flow {
    match kind {
        FlowKind::Dag => {
            let mut plan = Node::simple("plan", "brain", "json");
            plan.start = true;
            plan.persona = Some("Break the goal into clear, verifiable steps.".into());
            let mut work = Node::simple("work", "coder", "text");
            work.inputs.push(poimen_domain::flow::Input {
                name: "plan".into(),
                format: "json".into(),
            });
            Flow {
                version: VERSION_V2,
                relations: Vec::new(),
                notes: Vec::new(),
                kind: Some(FlowKind::Dag),
                coordinator: "plan".into(),
                description: description
                    .or_else(|| Some("Custom DAG flow with explicit node dependencies.".into())),
                summary: Some("Directed acyclic workflow from planner to implementer.".into()),
                when_to_use: Some(
                    "Use when steps have deterministic handoffs and fixed dependencies.".into(),
                ),
                example: Some("Plan a change and implement it in a single pass.".into()),
                max_attempts: Some(3),
                timeout_secs: Some(900),
                topics: Vec::new(),
                nodes: vec![plan, work],
                edges: vec![poimen_domain::flow::Edge {
                    from: "plan".into(),
                    to: "work".into(),
                    input: "plan".into(),
                }],
            }
        }
        FlowKind::OrchestratorWorker => {
            let mut orch = Node::simple("orchestrator", "brain", "json");
            orch.start = true;
            orch.persona = Some(
                "Decompose the goal into independent tasks and aggregate worker results.".into(),
            );
            orch.publishes = vec!["work".into()];
            orch.consumes = vec!["results".into()];

            let mut worker = Node::simple("worker", "coder", "text");
            worker.replicas = Some(2);
            worker.consumer_group = Some("workers".into());
            worker.persona =
                Some("Execute one task from the work topic and publish verified results.".into());
            worker.consumes = vec!["work".into()];
            worker.publishes = vec!["results".into()];

            Flow {
                version: VERSION_V2,
                relations: Vec::new(),
                notes: Vec::new(),
                kind: Some(FlowKind::OrchestratorWorker),
                coordinator: "orchestrator".into(),
                description: description.or_else(|| {
                    Some(
                        "Orchestrator fans out tasks to parallel workers over partitioned topics."
                            .into(),
                    )
                }),
                summary: Some("Central orchestrator with replicated worker pool.".into()),
                when_to_use: Some(
                    "Use when work splits into independent parallel subtasks.".into(),
                ),
                example: Some("Split a multi-module migration across parallel coders.".into()),
                max_attempts: Some(3),
                timeout_secs: Some(900),
                topics: vec![
                    TopicSpec {
                        name: "work".into(),
                        partitions: 2,
                        max_messages: Some(32),
                        description: Some("Subtasks dispatched by the orchestrator.".into()),
                    },
                    TopicSpec {
                        name: "results".into(),
                        partitions: 1,
                        max_messages: Some(32),
                        description: Some("Completed worker reports.".into()),
                    },
                ],
                nodes: vec![orch, worker],
                edges: Vec::new(),
            }
        }
        FlowKind::Hierarchical => {
            let mut director = Node::simple("director", "brain", "json");
            director.start = true;
            director.publishes = vec!["epics".into()];
            director.consumes = vec!["reports".into()];

            let mut manager = Node::simple("manager", "architect", "json");
            manager.consumes = vec!["epics".into(), "deliverables".into()];
            manager.publishes = vec!["tasks".into(), "reports".into()];

            let mut specialist = Node::simple("specialist", "coder", "text");
            specialist.replicas = Some(2);
            specialist.consumes = vec!["tasks".into()];
            specialist.publishes = vec!["deliverables".into()];

            Flow {
                version: VERSION_V2,
                relations: Vec::new(),
                notes: Vec::new(),
                kind: Some(FlowKind::Hierarchical),
                coordinator: "director".into(),
                description: description.or_else(|| {
                    Some("Three-tier hierarchy: director -> manager -> specialists.".into())
                }),
                summary: Some("Multi-tier delegation tree with rollup reporting.".into()),
                when_to_use: Some(
                    "Use for large cross-cutting changes needing domain leads.".into(),
                ),
                example: Some("Coordinate backend and UI sub-teams under one director.".into()),
                max_attempts: Some(3),
                timeout_secs: Some(900),
                topics: vec![
                    TopicSpec {
                        name: "epics".into(),
                        partitions: 1,
                        max_messages: Some(16),
                        description: None,
                    },
                    TopicSpec {
                        name: "tasks".into(),
                        partitions: 2,
                        max_messages: Some(32),
                        description: None,
                    },
                    TopicSpec {
                        name: "deliverables".into(),
                        partitions: 1,
                        max_messages: Some(32),
                        description: None,
                    },
                    TopicSpec {
                        name: "reports".into(),
                        partitions: 1,
                        max_messages: Some(16),
                        description: None,
                    },
                ],
                nodes: vec![director, manager, specialist],
                edges: Vec::new(),
            }
        }
        FlowKind::Blackboard => {
            let mut synth = Node::simple("synthesizer", "architect", "json");
            synth.start = true;
            synth.publishes = vec!["board".into()];
            synth.consumes = vec!["board".into()];

            let mut researcher = Node::simple("researcher", "researcher", "text");
            researcher.consumes = vec!["board".into()];
            researcher.publishes = vec!["board".into()];

            let mut auditor = Node::simple("auditor", "auditor", "text");
            auditor.consumes = vec!["board".into()];
            auditor.publishes = vec!["board".into()];

            Flow {
                version: VERSION_V2,
                relations: Vec::new(),
                notes: Vec::new(),
                kind: Some(FlowKind::Blackboard),
                coordinator: "synthesizer".into(),
                description: description.or_else(|| {
                    Some(
                        "Specialists iteratively post findings to a shared bounded blackboard."
                            .into(),
                    )
                }),
                summary: Some("Shared knowledge board for exploratory problem solving.".into()),
                when_to_use: Some(
                    "Use for open-ended diagnosis, architecture trade-offs, or security audits."
                        .into(),
                ),
                example: Some("Diagnose an intermittent concurrency bug across subsystems.".into()),
                max_attempts: Some(3),
                timeout_secs: Some(900),
                topics: vec![TopicSpec {
                    name: "board".into(),
                    partitions: 1,
                    max_messages: Some(24),
                    description: Some("Shared blackboard messages.".into()),
                }],
                nodes: vec![synth, researcher, auditor],
                edges: Vec::new(),
            }
        }
        FlowKind::Market => {
            let mut maker = Node::simple("market-maker", "reviewer", "json");
            maker.start = true;
            maker.publishes = vec!["rfp".into(), "award".into()];
            maker.consumes = vec!["bids".into()];

            let mut bidder_a = Node::simple("bidder-a", "architect", "text");
            bidder_a.consumes = vec!["rfp".into()];
            bidder_a.publishes = vec!["bids".into()];

            let mut bidder_b = Node::simple("bidder-b", "researcher", "text");
            bidder_b.consumes = vec!["rfp".into()];
            bidder_b.publishes = vec!["bids".into()];

            let mut builder = Node::simple("builder", "coder", "text");
            builder.consumes = vec!["award".into()];

            Flow {
                version: VERSION_V2,
                relations: Vec::new(),
                notes: Vec::new(),
                kind: Some(FlowKind::Market),
                coordinator: "market-maker".into(),
                description: description.or_else(|| {
                    Some("Competitive proposals evaluated before awarding implementation.".into())
                }),
                summary: Some("Market-style bidding between rival designs before build.".into()),
                when_to_use: Some(
                    "Use when multiple design approaches compete on trade-offs.".into(),
                ),
                example: Some("Compare two storage designs and implement the winner.".into()),
                max_attempts: Some(3),
                timeout_secs: Some(900),
                topics: vec![
                    TopicSpec {
                        name: "rfp".into(),
                        partitions: 1,
                        max_messages: Some(8),
                        description: Some("Problem statement and evaluation rubric.".into()),
                    },
                    TopicSpec {
                        name: "bids".into(),
                        partitions: 1,
                        max_messages: Some(16),
                        description: Some("Competing proposals.".into()),
                    },
                    TopicSpec {
                        name: "award".into(),
                        partitions: 1,
                        max_messages: Some(8),
                        description: Some("Winning design handed to implementation.".into()),
                    },
                ],
                nodes: vec![maker, bidder_a, bidder_b, builder],
                edges: Vec::new(),
            }
        }
    }
}

/// Validate a Flow document completely against the resolved local `Config`, returning every
/// domain and configuration diagnostic with severity (`error`/`warning`) and field path.
pub fn validate_flow_with_config(flow: &Flow, config: &Config) -> Vec<Diagnostic> {
    let mut diags = flow.diagnostics();
    validate_role_bindings(flow, config, &mut diags);
    diags
}

/// Produce the v3 scheduler contract only after structural and local role checks succeed.
pub fn compile_relationship_plan(flow: &Flow, config: &Config) -> Result<RelationshipPlan, String> {
    let plan = flow.compile_relationships()?;
    let mut diags = Vec::new();
    validate_role_bindings(flow, config, &mut diags);
    match diags.into_iter().find(Diagnostic::is_error) {
        Some(d) => Err(format!("{}: {}", d.path, d.message)),
        None => Ok(plan),
    }
}

fn validate_role_bindings(flow: &Flow, config: &Config, diags: &mut Vec<Diagnostic>) {
    let native = flow.version == poimen_domain::flow::VERSION_V3 && flow.requires_bindings();
    if flow.version == VERSION_V3 {
        let agents: BTreeMap<_, _> = flow.nodes.iter().map(|n| (n.id.as_str(), n)).collect();
        for (i, relation) in flow.relations.iter().enumerate() {
            if let Relation::Delegates(c) = relation
                && let Some(node) = agents.get(c.from.as_str())
                && let Some(role) = config.roles.get(&node.role)
                && !role.can_spawn
            {
                diags.push(Diagnostic::error(
                    format!("relations[{i}].from"),
                    "delegation_forbidden",
                    format!(
                        "role '{}' on '{}' lacks can_spawn for delegation",
                        role.name, node.id
                    ),
                ));
            }
        }
    }
    for (ni, node) in flow.nodes.iter().enumerate() {
        let base = format!("nodes[{ni}]");
        let Some(role) = config.roles.get(&node.role) else {
            diags.push(Diagnostic::error(
                format!("{base}.role"),
                "unknown_role",
                format!("unknown role '{}' on node '{}'", node.role, node.id),
            ));
            continue;
        };
        if flow.version != VERSION_V3
            && !(Requirement {
                format: &node.output,
                input_revision: "preview",
            })
            .valid()
        {
            diags.push(Diagnostic::error(
                format!("{base}.output"),
                "unsupported_output_format",
                format!(
                    "unsupported evidence format '{}' on node '{}'",
                    node.output, node.id
                ),
            ));
        }
        if let Some(declared) = node.max_permission_ceiling.as_deref()
            && let Some(declared_ceiling) = PermissionCeiling::parse_str(declared)
            && node.requires.is_none()
            && role.ceiling() > declared_ceiling
        {
            diags.push(Diagnostic::error(
                format!("{base}.max_permission_ceiling"),
                "role_exceeds_node_ceiling",
                format!(
                    "node '{}' assigns role '{}' ({}) exceeding its max_permission_ceiling '{}'",
                    node.id,
                    role.name,
                    role.ceiling().as_str(),
                    declared_ceiling.as_str()
                ),
            ));
        }

        // Validate optional vendor override against role limits & capabilities.
        let effective_vendor_name = node.vendor.as_deref().unwrap_or(role.vendor.as_str());
        if let Some(req_vendor) = node.vendor.as_deref() {
            match config.vendors.get(req_vendor) {
                None => {
                    diags.push(Diagnostic::error(
                        format!("{base}.vendor"),
                        "unknown_vendor",
                        format!(
                            "node '{}' requests unknown vendor '{}'",
                            node.id, req_vendor
                        ),
                    ));
                }
                Some(vspec) if vspec.disabled => {
                    diags.push(Diagnostic::error(
                        format!("{base}.vendor"),
                        "disabled_vendor",
                        format!(
                            "node '{}' requests disabled vendor '{}'",
                            node.id, req_vendor
                        ),
                    ));
                }
                Some(vspec) => {
                    let execution_vendor = if native {
                        crate::bindings::native_backend(req_vendor)
                            .and_then(|name| config.vendors.get(name))
                    } else {
                        Some(vspec)
                    };
                    let missing: Vec<_> = role
                        .required_capabilities
                        .iter()
                        .copied()
                        .filter(|cap| {
                            !execution_vendor
                                .is_some_and(|v| v.adapter().capabilities().contains(cap))
                        })
                        .collect();
                    if !missing.is_empty() {
                        diags.push(Diagnostic::error(
                            format!("{base}.vendor"),
                            "vendor_lacks_role_capability",
                            format!(
                                "node '{}' vendor '{}' does not satisfy role '{}' required capabilities ({:?})",
                                node.id, req_vendor, role.name, missing
                            ),
                        ));
                    }
                    if !native
                        && vspec.acp_mode.is_some()
                        && let Err(reason) = vspec.mode(None, role.ceiling())
                    {
                        diags.push(Diagnostic::error(
                            format!("{base}.vendor"),
                            "vendor_exceeds_role_ceiling",
                            format!(
                                "node '{}' vendor '{}' cannot honor role '{}' permission ceiling '{}' ({reason})",
                                node.id,
                                req_vendor,
                                role.name,
                                role.ceiling().as_str()
                            ),
                        ));
                    }
                    let in_role_list =
                        req_vendor == role.vendor || role.fallback.iter().any(|f| f == req_vendor);
                    if !in_role_list && !role.fallback.is_empty() {
                        diags.push(Diagnostic::error(
                            format!("{base}.vendor"),
                            "vendor_outside_role_policy",
                            format!(
                                "node '{}' vendor '{}' is outside role '{}' allowed vendors (primary '{}' + fallback {:?})",
                                node.id, req_vendor, role.name, role.vendor, role.fallback
                            ),
                        ));
                    }
                }
            }
        }

        if let Some(req) = &node.requires
            && let Some(vendor) = config.vendors.get(effective_vendor_name)
        {
            for name in &req.capabilities {
                let cap = serde::de::value::StrDeserializer::<serde::de::value::Error>::new(name);
                let code =
                    match <poimen_providers::Capability as serde::Deserialize>::deserialize(cap) {
                        Ok(cap) if vendor.adapter().require(&[cap]).is_ok() => continue,
                        Ok(_) => "missing_capability",
                        Err(_) => "unknown_capability",
                    };
                diags.push(Diagnostic::error(format!("{base}.requires.capabilities"), code,
                    format!("Select a supported adapter capability; {effective_vendor_name} cannot provide {name}")));
            }
        }

        // Validate optional model hint against effective vendor capabilities.
        if let Some(model) = node.model.as_deref()
            && let Some(vspec) = config.vendors.get(effective_vendor_name)
        {
            if let Some(role_model) = role.model.as_deref()
                && role_model != model
                && role.read_only_default
            {
                diags.push(Diagnostic::warning(
                    format!("{base}.model"),
                    "model_overrides_role_default",
                    format!(
                        "node '{}' overrides role '{}' default model '{}' with '{}'",
                        node.id, role.name, role_model, model
                    ),
                ));
            }
            if vspec.model_flag.is_none()
                && vspec.adapter() != poimen_providers::Adapter::Simulator
                && vspec.adapter() != poimen_providers::Adapter::Acp
            {
                diags.push(Diagnostic::warning(
                    format!("{base}.model"),
                    "vendor_has_no_model_flag",
                    format!(
                        "node '{}' specifies model '{}' but vendor '{}' has no model_flag configured",
                        node.id, model, vspec.name
                    ),
                ));
            }
        }
    }
}

/// Validate a typed flow against the resolved role catalog and an authorized permission ceiling.
///
/// Rejects unknown roles, unsupported output formats, any node whose role exceeds `max_ceiling`
/// or its own `max_permission_ceiling`, any vendor/model violating role bounds, and any role with
/// `can_spawn = true` when `!allow_spawn`.
pub fn validate_against_ceiling(
    flow: &Flow,
    config: &Config,
    max_ceiling: PermissionCeiling,
    allow_spawn: bool,
) -> Result<(), String> {
    if let Some(err) = validate_flow_with_config(flow, config)
        .into_iter()
        .find(Diagnostic::is_error)
    {
        return Err(err.message);
    }
    for node in &flow.nodes {
        let role = config
            .roles
            .get(&node.role)
            .ok_or_else(|| format!("unknown role '{}' on node '{}'", node.role, node.id))?;
        let effective = role.ceiling();
        if effective > max_ceiling {
            return Err(format!(
                "node '{}' requests role '{}' with permission ceiling '{}' exceeding authorized ceiling '{}'",
                node.id,
                role.name,
                effective.as_str(),
                max_ceiling.as_str()
            ));
        }
        if !allow_spawn && role.can_spawn {
            return Err(format!(
                "node '{}' requests role '{}' with can_spawn=true, exceeding authorized permissions",
                node.id, role.name
            ));
        }
        if let Some(declared) = node.max_permission_ceiling.as_deref() {
            let declared_ceiling = PermissionCeiling::parse_str(declared).ok_or_else(|| {
                format!(
                    "invalid max_permission_ceiling {:?} on node '{}'",
                    declared, node.id
                )
            })?;
            if declared_ceiling > max_ceiling {
                return Err(format!(
                    "node '{}' declares max_permission_ceiling '{}' exceeding authorized ceiling '{}'",
                    node.id,
                    declared_ceiling.as_str(),
                    max_ceiling.as_str()
                ));
            }
        }
    }
    Ok(())
}

/// Validate a generated or derived flow proposal against an optional baseline template and ceiling.
///
/// Rejects any generated plan that widens `permission_ceiling` or enables `can_spawn` relative to
/// the baseline template (overall or per matching node ID) or relative to `max_ceiling`.
pub fn validate_generated_proposal(
    proposal: &Flow,
    baseline: Option<&Flow>,
    config: &Config,
    max_ceiling: PermissionCeiling,
    allow_spawn: bool,
) -> Result<(), String> {
    validate_against_ceiling(proposal, config, max_ceiling, allow_spawn)?;
    let Some(base) = baseline else {
        return Ok(());
    };
    base.validate()?;
    let mut base_max = PermissionCeiling::Deny;
    let mut base_allows_spawn = false;
    let mut base_nodes = BTreeMap::new();
    for node in &base.nodes {
        let role = config.roles.get(&node.role).ok_or_else(|| {
            format!(
                "baseline node '{}' references unknown role '{}'",
                node.id, node.role
            )
        })?;
        let ceiling = role.ceiling();
        if ceiling > base_max {
            base_max = ceiling;
        }
        if role.can_spawn {
            base_allows_spawn = true;
        }
        base_nodes.insert(node.id.as_str(), (ceiling, role.can_spawn));
    }
    for node in &proposal.nodes {
        let role = &config.roles[&node.role];
        let ceiling = role.ceiling();
        if ceiling > base_max {
            return Err(format!(
                "generated plan node '{}' requests permission ceiling '{}' exceeding baseline ceiling '{}'",
                node.id,
                ceiling.as_str(),
                base_max.as_str()
            ));
        }
        if role.can_spawn && !base_allows_spawn {
            return Err(format!(
                "generated plan node '{}' requests can_spawn=true not permitted by baseline",
                node.id
            ));
        }
        if let Some(&(orig_ceiling, orig_spawn)) = base_nodes.get(node.id.as_str()) {
            if ceiling > orig_ceiling {
                return Err(format!(
                    "generated plan node '{}' widens permission ceiling from '{}' to '{}'",
                    node.id,
                    orig_ceiling.as_str(),
                    ceiling.as_str()
                ));
            }
            if role.can_spawn && !orig_spawn {
                return Err(format!(
                    "generated plan node '{}' widens can_spawn from false to true",
                    node.id
                ));
            }
        }
    }
    Ok(())
}

/// Show the exact TOML representation stored on disk for a Flow pattern.
pub fn preview_toml(flow: &Flow) -> Result<String, String> {
    toml::to_string_pretty(flow).map_err(|e| e.to_string())
}

/// A directory selected by a local operator for standalone pattern sources.
pub fn check_library_dir(dir: &Path) -> std::io::Result<bool> {
    check_root(dir)
}

/// A recovery record contains at most one raw document and its last graph, JSON escaped.
pub fn read_private_canvas_draft(path: &Path) -> std::io::Result<String> {
    read_limited(
        path,
        16 * MAX_DOCUMENT_BYTES as u64,
        Some(crate::load::euid()),
    )
}

pub fn read_library_source(path: &Path) -> std::io::Result<String> {
    check_root(path.parent().ok_or(std::io::ErrorKind::InvalidInput)?)?;
    read_limited(path, MAX_DOCUMENT_BYTES as u64, None)
}

pub fn write_library_source(path: &Path, content: &str, replace: bool) -> std::io::Result<()> {
    let dir = path.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
    check_root(dir)?;
    write_private(path, content.as_bytes(), replace)?;
    fs::File::open(dir)?.sync_all()
}
