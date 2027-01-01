//! A proposal is an untrusted, bounded patch. Preview and apply both validate
//! against the reviewed source. Only explicit send creates an assistant turn.
use super::{CanvasView, FormField, FormKind, PatternsStudio, StudioEffect, StudioForm};
use poimen_config::{Config, PermissionCeiling, accounts, patterns};
use poimen_domain::{
    flow::{Flow, Node},
    thread::{Ending, ItemKind, ThreadChange},
};
use poimen_protocol::v2::{git::GitPath, threads::PermissionMode};
use poimen_sdk::{
    ControlClient,
    control::{Operation, Reply, Uuid},
};
use ratatui::{
    Frame,
    layout::Rect,
    widgets::{Paragraph, Wrap},
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    path::PathBuf,
    sync::mpsc,
    time::{Duration, Instant},
};

pub fn revision(source: &str) -> String {
    format!("{:x}", Sha256::digest(source.as_bytes()))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Patch {
    base: String,
    operations: Vec<Edit>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Edit {
    AddReader {
        id: String,
        role: String,
        vendor: String,
        model: Option<String>,
        output: String,
    },
    Feed {
        from: String,
        to: String,
        input: String,
        output: Option<String>,
    },
    Model {
        node: String,
        model: String,
    },
}

fn preview(
    base: &str,
    graph: &Flow,
    config: &Config,
    ceiling: PermissionCeiling,
    response: &str,
) -> Result<(Flow, Vec<String>), String> {
    if response.len() > 32768 {
        return Err("Proposal exceeds 32 KiB".into());
    }
    let patch: Patch = serde_json::from_str(response).map_err(|e| e.to_string())?;
    if patch.base != base {
        return Err("Stale proposal base. Generate again.".into());
    }
    if !(1..=32).contains(&patch.operations.len()) {
        return Err("Expected 1 to 32 edits".into());
    }
    let mut flow = graph.clone();
    let mut diff = Vec::new();
    for edit in patch.operations {
        match edit {
            Edit::AddReader {
                id,
                role,
                vendor,
                model,
                output,
            } => {
                let spec = config.roles.get(&role).ok_or("Unknown role")?;
                if spec.ceiling() != PermissionCeiling::Deny || spec.can_spawn {
                    return Err("New members must have a read-only, non-spawning role".into());
                }
                if flow.version == poimen_domain::flow::VERSION {
                    flow.version = poimen_domain::flow::VERSION_V2;
                    diff.push("~ Flow schema 1 -> 2 (per-node assistant binding)".into());
                }
                let mut n = Node::simple(&id, &role, &output);
                n.vendor = Some(vendor.clone());
                n.model = model;
                n.max_permission_ceiling = Some("deny".into());
                diff.push(format!("+ {id} ({role}): {vendor} / {} | permission: deny | skills: {} | output: {output}",
                    n.model.as_deref().or(spec.model.as_deref()).unwrap_or("vendor default"),spec.skills.join(", ")));
                flow.nodes.push(n);
            }
            Edit::Feed {
                from,
                to,
                input,
                output,
            } => {
                let i = flow
                    .nodes
                    .iter()
                    .position(|n| n.id == from)
                    .ok_or("Unknown source")?;
                let j = flow
                    .nodes
                    .iter()
                    .position(|n| n.id == to)
                    .ok_or("Unknown target")?;
                if flow.is_event_driven() {
                    return Err("Named input feeds require a DAG".into());
                }
                if flow.edges.iter().any(|e| e.from == from && e.to == to) {
                    return Err("Dependency already exists".into());
                }
                let typed = flow.version == poimen_domain::flow::VERSION_V3;
                let output = output.as_deref().unwrap_or("result");
                if !typed && output != "result" {
                    return Err("Unknown output port".into());
                }
                let format = if output == "result" {
                    &flow.nodes[i].output
                } else {
                    &flow.nodes[i]
                        .outputs
                        .iter()
                        .find(|p| p.name == output)
                        .ok_or("Unknown output port")?
                        .format
                }
                .clone();
                let count = flow.relations.len();
                super::diagram::wire_output(&mut flow, i, j, output, &input)?;
                if typed && flow.relations.len() <= count {
                    return Err("Dependency already exists".into());
                }
                let output = if typed { output } else { "out" };
                let dst = &flow.nodes[j];
                let vendor = dst
                    .vendor
                    .as_deref()
                    .or_else(|| config.roles.get(&dst.role).map(|r| r.vendor.as_str()))
                    .unwrap_or("unresolved");
                diff.push(format!(
                    "+ Share {format} data: {from}.{output} -> {to}.{input} ({vendor})"
                ));
            }
            Edit::Model { node, model } => {
                let n = flow
                    .nodes
                    .iter_mut()
                    .find(|n| n.id == node)
                    .ok_or("Unknown node")?;
                diff.push(format!(
                    "~ Model {node}: {} -> {model}",
                    n.model.as_deref().unwrap_or("role default")
                ));
                n.model = Some(model);
            }
        }
    }
    let allow_spawn = graph.nodes.iter().any(|node| {
        config
            .roles
            .get(&node.role)
            .is_some_and(|role| role.can_spawn)
    });
    patterns::validate_generated_proposal(&flow, Some(graph), config, ceiling, allow_spawn)?;
    Ok((flow, diff))
}

#[derive(Clone, Debug)]
pub struct AssistantRequest {
    pub vendor: String,
    pub account: String,
    pub text: String,
    base: String,
    mode: PermissionMode,
}

#[derive(Default)]
pub(super) struct Panel {
    request: Option<AssistantRequest>,
    response: Option<String>,
    diff: Vec<String>,
    rx: Option<mpsc::Receiver<Result<String, String>>>,
    message: String,
}

impl PatternsStudio {
    fn preview_proposal(&self, text: &str) -> Result<(Flow, Vec<String>), String> {
        let graph = self.draft.as_ref().ok_or("Missing source")?.graph();
        let project = self.cwd.join(".poimen/config.toml");
        let current = poimen_config::load(
            &self.config_root,
            Some(&project),
            poimen_local::current_uid(),
        )
        .map_err(|e| e.to_string())?
        .config;
        let mut ceiling = self
            .config
            .threads
            .permission_ceiling
            .min(current.threads.permission_ceiling);
        if let Some(library) = &self.library
            && let Some(grant) =
                library.proposal_ceiling(&self.config_root, &self.cwd, graph.requires_bindings())?
        {
            ceiling = ceiling.min(grant);
        }
        let (flow, diff) = preview(&self.proposal_base()?, graph, &self.config, ceiling, text)?;
        if flow
            .nodes
            .iter()
            .any(|node| self.config.roles.get(&node.role) != current.roles.get(&node.role))
        {
            return Err(
                "Role permissions or settings changed. Reopen Studio and review again.".into(),
            );
        }
        Ok((flow, diff))
    }

    fn proposal_base(&self) -> Result<String, String> {
        let draft = self.draft.as_ref().ok_or("Missing source")?;
        let digest = revision(draft.source());
        Ok(match self.library_revision() {
            Some(rev) => format!("{rev}/{digest}"),
            None => digest,
        })
    }

    fn check_proposal_head(&mut self) -> Result<(), String> {
        let Some(p) = self.current_pattern().filter(|p| p.path.is_some()) else {
            return Ok(());
        };
        let (tier, name) = (p.tier, p.name.clone());
        if let Some(lib) = &mut self.library {
            let head = lib.head(tier, &name)?;
            let result = lib.command(
                tier,
                poimen_sdk::library::Command::Open {
                    id: head.id,
                    revision: None,
                    offset: 0,
                },
            )?;
            if !matches!(result,poimen_sdk::library::Answer::Content {entry,..} if entry.revision==head.revision)
            {
                return Err(
                    "Stale library revision. Reopen the pattern before applying a proposal.".into(),
                );
            }
        }
        Ok(())
    }

    pub(super) fn prompt(&mut self) {
        self.view = CanvasView::Proposal;
        if self.proposal.rx.is_some() {
            self.notice = "Assistant is working".into();
            return;
        }
        if let Err(e) = self.ensure_editable() {
            self.notice = e;
            return;
        }
        let mut choices = vec!["(select assistant)".to_owned()];
        match self
            .library
            .as_mut()
            .ok_or_else(|| "Select a connected workspace first".to_owned())
            .and_then(|lib| lib.assistants())
        {
            Ok(accounts) => choices.extend(accounts),
            Err(e) => {
                self.notice = e;
                return;
            }
        }
        if choices.len() == 1 {
            self.notice = "No installed native assistant account is available".into();
            return;
        }
        self.form = Some(StudioForm::fields(
            FormKind::Prompt,
            "Propose a canvas change",
            vec![
                FormField::choice(
                    "Assistant",
                    &choices[0],
                    choices.clone(),
                    "Select an account and provider",
                ),
                FormField::text(
                    "Request",
                    "",
                    "Describe a read-only member, named feed or model change",
                ),
            ],
        ));
    }

    pub(super) fn prepare_prompt(&mut self, form: &StudioForm) -> Result<StudioEffect, String> {
        self.ensure_editable()?;
        let parts: Vec<_> = form.val(0).split(" / ").collect();
        if parts.len() != 3 {
            return Err("Select an assistant account".into());
        }
        let ask = form.val(1).trim();
        if ask.is_empty() || ask.len() > 2048 {
            return Err("Request must be 1 to 2048 bytes".into());
        }
        let draft = self.draft.as_ref().ok_or("Missing source")?;
        let base = self.proposal_base()?;
        let graph = draft.graph();
        let mut context = Vec::new();
        for n in &graph.nodes {
            context.push(format!(
                "{}: role={}, vendor={}, model={}, output={}, inputs={:?}, outputs={:?}",
                n.id,
                n.role,
                n.vendor.as_deref().unwrap_or("role default"),
                n.model.as_deref().unwrap_or("role default"),
                n.output,
                n.inputs,
                n.outputs
            ));
        }
        let text = format!(
            "Return only one JSON object with base and operations (1..32). No tools. Supported operations:\n{{\"op\":\"add_reader\",\"id\":\"...\",\"role\":\"reviewer\",\"vendor\":\"codex\",\"model\":null,\"output\":\"text\"}}\n{{\"op\":\"feed\",\"from\":\"...\",\"to\":\"...\",\"input\":\"...\"}}\n{{\"op\":\"model\",\"node\":\"...\",\"model\":\"...\"}}\nBase: {base}\n{}\nEdges: {:?}\nRelations: {:?}\nAuthor request: {ask}",
            context.join("\n"),
            graph.edges,
            graph.relations
        );
        if text.len() > 24576 {
            return Err("Reviewed graph context exceeds 24 KiB".into());
        }
        let mode = match self.config.vendors.get(parts[0]) {
            Some(spec)
                if parts[0] == "codex-acp"
                    && !spec.acp_modes.contains_key(&PermissionCeiling::Deny)
                    && spec
                        .acp_modes
                        .get(&PermissionCeiling::Ask)
                        .is_some_and(|m| m == "read-only") =>
            {
                PermissionMode::Ask
            }
            _ => PermissionMode::Deny,
        };
        self.proposal = Panel {
            request: Some(AssistantRequest {
                vendor: parts[0].into(),
                account: parts[2].into(),
                text,
                base,
                mode,
            }),
            ..Panel::default()
        };
        self.scroll_y = 0;
        Ok(StudioEffect::Stay)
    }

    pub(super) fn request_proposal(&mut self) -> Result<StudioEffect, String> {
        self.ensure_editable()?;
        let req = self
            .proposal
            .request
            .as_ref()
            .ok_or("Press P to compose a proposal")?;
        if self.proposal.rx.is_some() || self.proposal.response.is_some() {
            return Err("This request has already been sent".into());
        }
        if self.proposal_base()? != req.base {
            return Err("Stale request. Review a new prompt.".into());
        }
        let req = req.clone();
        self.check_proposal_head()?;
        Ok(StudioEffect::AskAssistant(req))
    }

    pub fn start_proposal(&mut self, req: AssistantRequest, socket: PathBuf, workspace: String) {
        let cwd = self.cwd.clone();
        let (tx, rx) = mpsc::channel();
        self.proposal.rx = Some(rx);
        self.proposal.message = "Waiting for selected assistant".into();
        std::thread::spawn(move || {
            let _ = tx.send(ask(&req, socket, workspace, cwd));
        });
    }

    pub fn poll_proposal(&mut self) -> bool {
        let Some(rx) = &self.proposal.rx else {
            return false;
        };
        let result = match rx.try_recv() {
            Ok(r) => r,
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(mpsc::TryRecvError::Disconnected) => Err("Assistant connection closed".into()),
        };
        self.proposal.rx = None;
        self.proposal.message = match result.and_then(|s| self.review_proposal(&s)) {
            Err(e) => e,
            Ok(()) => "Review the diff. A applies it to the draft.".into(),
        };
        self.notice = self.proposal.message.clone();
        true
    }

    pub fn review_proposal(&mut self, text: &str) -> Result<(), String> {
        self.ensure_editable()?;
        self.proposal.diff.clear();
        self.proposal.response = None;
        let (_, diff) = self.preview_proposal(text)?;
        self.proposal.diff = diff;
        self.proposal.response = Some(text.into());
        self.scroll_y = 0;
        Ok(())
    }

    pub(super) fn apply_proposal(&mut self) -> Result<(), String> {
        self.ensure_editable()?;
        self.check_proposal_head()?;
        let response = self
            .proposal
            .response
            .as_deref()
            .ok_or("Review a proposal first")?;
        let (graph, _) = self.preview_proposal(response)?;
        self.draft.as_mut().unwrap().patch(&graph)?;
        self.sync_from_draft();
        self.proposal = Panel::default();
        self.notice = "Applied to draft".into();
        Ok(())
    }

    pub(super) fn draw_proposal(&self, frame: &mut Frame<'_>, area: Rect) {
        let panel = &self.proposal;
        let text = if !panel.diff.is_empty() {
            format!(
                "Proposed changes\n{}\n{}",
                panel.diff.join("\n"),
                panel.message
            )
        } else if let Some(req) = &panel.request {
            format!(
                "To {} / {}\n{}\n\n{}",
                req.vendor, req.account, req.text, panel.message
            )
        } else {
            "P: choose an assistant and describe the change".into()
        };
        frame.render_widget(
            Paragraph::new(text)
                .wrap(Wrap { trim: false })
                .scroll((self.scroll_y.min(u16::MAX.into()) as u16, 0)),
            area,
        );
    }
}

fn ask(
    req: &AssistantRequest,
    socket: PathBuf,
    workspace: String,
    cwd: PathBuf,
) -> Result<String, String> {
    let soon = || Instant::now() + Duration::from_secs(5);
    let mut client = ControlClient::connect_until(&socket, soon()).map_err(|e| e.to_string())?;
    let mut call = |op| client.call_until(op, soon()).map_err(|e| e.to_string());
    let Reply::Thread { thread: info } = call(Operation::ThreadCreate {
        workspace,
        request_id: Uuid::now_v7(),
        title: "Canvas proposal".into(),
        cwd: GitPath::new(cwd.as_os_str().as_encoded_bytes()),
        role: None,
        mode: Some(req.mode),
        account: Some(req.account.clone()),
    })?
    else {
        return Err("Expected assistant thread".into());
    };
    let thread = info.thread;
    let vendor = Some(req.vendor.clone());
    let Reply::ThreadAccess { access } = call(Operation::ThreadAccess {
        thread,
        vendor: vendor.clone(),
    })?
    else {
        return Err("Missing assistant access policy".into());
    };
    if let Some(problem) = &access.problem {
        return Err(format!(
            "Selected assistant cannot start a read-only turn: {problem}"
        ));
    }
    if access.mode != Some(req.mode)
        || (req.mode == PermissionMode::Ask
            && (req.vendor != "codex-acp" || access.native.as_deref() != Some("read-only")))
        || !access.account.as_ref().is_some_and(|a| {
            a.id == req.account && a.provider == accounts::chat_provider(&req.vendor)
        })
    {
        return Err(
            "Selected assistant cannot honor the reviewed account and read-only mode".into(),
        );
    }
    let turn = Uuid::now_v7();
    let Reply::ThreadMessage { message } = call(Operation::ThreadSend {
        thread,
        request_id: turn,
        vendor,
        text: req.text.clone(),
    })?
    else {
        return Err("Expected assistant turn".into());
    };
    if message.thread != thread || message.message != turn {
        return Err("Assistant turn mismatch".into());
    }
    let until = Instant::now() + Duration::from_secs(120);
    let mut cursor = 0;
    let mut current = None;
    let mut output = String::new();
    let mut failure = None;
    let mut reason = String::new();
    while Instant::now() < until {
        let Reply::ThreadEvents { page } = call(Operation::ThreadRead {
            thread,
            after: cursor,
            wait_ms: 1000,
        })?
        else {
            return Err("Expected assistant events".into());
        };
        for e in page.events {
            cursor = e.seq;
            if e.turn != turn {
                continue;
            }
            match e.change {
                ThreadChange::ItemOpened {
                    kind: ItemKind::Request,
                    ..
                } => {
                    call(Operation::ThreadInterrupt { thread, turn })?;
                    return Err(format!(
                        "Assistant requested access outside the proposal. Interrupted thread {thread}"
                    ));
                }
                ThreadChange::ItemOpened {
                    item,
                    kind: ItemKind::Error,
                    ..
                } => {
                    failure = Some(item);
                    reason.clear();
                }
                ThreadChange::ItemText { item, text } if failure.as_ref() == Some(&item) => {
                    reason.extend(
                        text.chars()
                            .take(256usize.saturating_sub(reason.chars().count())),
                    );
                }
                ThreadChange::ItemOpened {
                    item,
                    kind: ItemKind::AgentMessage,
                    ..
                } => {
                    current = Some(item);
                    output.clear();
                }
                ThreadChange::ItemText { item, text } if Some(&item) == current.as_ref() => {
                    if output.len() + text.len() > 32768 {
                        return Err("Assistant exceeded proposal limit".into());
                    }
                    output.push_str(&text);
                }
                ThreadChange::TurnEnded {
                    ending: Ending::Done,
                } => return Ok(output),
                ThreadChange::TurnEnded { ending } => {
                    return Err(format!(
                        "Assistant turn {}: {reason} (thread {thread})",
                        ending.as_str()
                    ));
                }
                _ => {}
            }
        }
    }
    call(Operation::ThreadInterrupt { thread, turn })?;
    Err(format!(
        "Assistant response timed out. Interrupted thread {thread}"
    ))
}
