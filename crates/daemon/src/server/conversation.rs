//! Turns of a conversation: one agent process on pipes for each thread that is
//! in use. What the agent says is saved before it is confirmed or answered.
use super::control::{level, thread_limits};
use super::{Shared, capacity, handle_stop, lock, start_reserved};
use crate::ThreadError;
use crate::agent_channel::{AgentChannel, Received};
use crate::git::checkpoints::{self, Capture};
use crate::store::ThreadRecord;
use crate::transport::session_dir;
use poimen_config::{VendorSpec, is_command_on_path};
use poimen_domain::session::SessionId;
use poimen_domain::thread::{AgentEvent, STEER_ITEM};
use poimen_domain::topology::MachineId;
use poimen_protocol::holder::FrameKind;
use poimen_protocol::v2::threads::TurnCheckpoint;
use poimen_protocol::v2::threads::{MAX_MESSAGE, RequestAnswer, SentMessage, ThreadRequest};
use poimen_protocol::{ErrorCode, ResponseBody};
use poimen_providers::acp::{Acp, Fault, Origin, failure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::thread;
use std::time::{Duration, Instant};
use uuid::Uuid;

/// Checkpoints kept per thread, and for how long (ADR-0022 §4).
// ponytail: fixed limits; move them to `[threads]` if someone needs others.
const KEEP_TURNS: usize = 100;
const KEEP_MS: i64 = 30 * 24 * 3600 * 1000;
/// No checkpoint once the objects of the repository take more than this.
pub(super) const MAX_OBJECTS: u64 = 8 << 30;

/// Capture the folder of `thread` at one edge of `turn`. A failure is recorded
/// and, at the start, told in the turn; it never changes how the turn goes.
pub(super) fn checkpoint(shared: &Shared, thread: Uuid, turn: Uuid, edge: &'static str) {
    let Ok(record) = lock(&shared.store).thread(thread) else {
        return;
    };
    let refname = format!("{}/{thread}/{turn}-{edge}", checkpoints::ROOT);
    let message = format!("poimen checkpoint\n\nthread {thread}\nturn {turn}\nedge {edge}");
    let (state, commit, detail) =
        match checkpoints::capture(&record.cwd, &refname, &message, MAX_OBJECTS) {
            Ok(Capture::Saved { commit, skipped }) => {
                let left = (!skipped.is_empty())
                    .then(|| format!("left out, over 50 MiB: {}", skipped.join(", ")));
                ("saved", Some(commit), left)
            }
            Ok(Capture::NotGit) => ("none", None, None),
            Ok(Capture::Full { used }) => (
                "skipped",
                None,
                Some(format!("the repository already takes {} MiB", used >> 20)),
            ),
            Err(e) => ("failed", None, Some(e)),
        };
    let point = TurnCheckpoint {
        turn,
        edge: edge.into(),
        state: state.into(),
        refname: commit.as_ref().map(|_| refname),
        commit,
        detail: detail.clone(),
        at_ms: now_ms() as i64,
    };
    let mut store = lock(&shared.store);
    let _ = store.record_checkpoint(thread, turn, &point);
    if edge == "start" && matches!(state, "failed" | "skipped") {
        let why = detail.unwrap_or_default();
        let text = format!("No checkpoint at the start of this turn: {why}. The turn goes on.");
        let _ = store.notice(&owner(shared), thread, "checkpoint", &text);
    }
    drop(store);
    if edge == "end" {
        prune(shared, thread, &record.cwd);
    }
    shared.control.signal();
}

/// Keep the checkpoints of the last turns, never one that is being read.
fn prune(shared: &Shared, thread: Uuid, cwd: &std::path::Path) {
    if restoring(shared, cwd) {
        return;
    }
    let Ok(all) = lock(&shared.store).thread_checkpoints(thread) else {
        return;
    };
    let mut turns: Vec<Uuid> = vec![];
    for point in &all {
        if !turns.contains(&point.turn) {
            turns.push(point.turn);
        }
    }
    let old = turns.len().saturating_sub(KEEP_TURNS);
    let oldest = now_ms() as i64 - KEEP_MS;
    let in_use = lock(&shared.checkpoints_in_use).clone();
    let gone: Vec<String> = all
        .iter()
        .filter(|p| turns[..old].contains(&p.turn) || p.at_ms < oldest)
        .filter_map(|p| p.refname.clone())
        .filter(|r| !in_use.contains(r))
        .collect();
    if !gone.is_empty() && checkpoints::delete(cwd, &gone).is_ok() {
        let _ = lock(&shared.store).forget_checkpoints(thread, &gone);
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// From the start of the process until it accepts a message.
const START_LIMIT: Duration = Duration::from_secs(60);
const READ_WAIT: Duration = Duration::from_secs(30);

pub(super) type Live = BTreeMap<Uuid, Arc<Mutex<Talk>>>;

struct AcpRole {
    config: poimen_config::Config,
    role: String,
    vendor: String,
    ceiling: poimen_config::PermissionCeiling,
}

struct Agent {
    billing: Option<poimen_providers::acp::NativeBilling>,
    reviewed: Option<poimen_config::PermissionCeiling>,
    deny_tools: bool,
    program: String,
    args: Vec<String>,
    mode: String,
    /// All the modes that the limits allow.
    allowed: Vec<String>,
    /// The id of the account it runs with (#474).
    account: Option<String>,
    /// Only for this process: account profile and, when a role is set, `$POIMEN_*` (#549).
    env: BTreeMap<String, String>,
    /// Deferred until a process actually starts so read-only checks create no files.
    role: Option<AcpRole>,
}

/// Locked after `Shared::conversations` and before the store.
pub(super) struct Talk {
    acp: Acp,
    /// Present once there can be a process.
    session: Option<SessionId>,
    /// Present once the process runs.
    out: Option<AgentChannel>,
    lines: Vec<String>,
    input_seq: u64,
    /// The message of the active turn, until the agent can take it.
    message: Option<String>,
    /// It takes no more messages. They wait for the next process.
    closing: bool,
    /// Goes before the first message if the agent could not go on with its
    /// earlier session (P66).
    summary: Option<String>,
    /// Points a new ACP session at its private role and skills bundle (#549).
    role_note: Option<String>,
}

/// What a new daemon needs to go on with the agent. Lines are saved here before
/// the agent gets them. If another version cannot read it, the turn fails.
#[derive(Serialize, Deserialize)]
struct Connection {
    acp: Acp,
    /// The number of the last line that the agent got before `lines`. The
    /// holder drops the ones that it already had.
    input_seq: u64,
    lines: Vec<String>,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    role_note: Option<String>,
}

impl Talk {
    /// Its state once `lines` are sent too. `None` if nobody can go on with it.
    // ponytail: built whole for every frame, with the text of the tools in
    // progress. Save parts if it gets large.
    fn connection(&self, acp: &Acp, lines: &[String]) -> Option<String> {
        if self.closing {
            return None;
        }
        let connection = Connection {
            acp: acp.clone(),
            input_seq: self.input_seq,
            lines: self.lines.iter().chain(lines).cloned().collect(),
            summary: self.summary.clone(),
            role_note: self.role_note.clone(),
        };
        serde_json::to_string(&connection).ok()
    }

    /// Everything in `lines` is already saved. The message is saved with its
    /// turn: a new daemon gives it the same number, and it does not arrive twice.
    fn prepare(&mut self, shared: &Shared, thread: Uuid) -> Result<(), Vec<AgentEvent>> {
        if self.acp.ready()
            && let Some(mut message) = self.message.take()
        {
            if let Some(summary) = self.summary.as_ref().filter(|_| !self.acp.continued()) {
                message = format!("{summary}\n\n{message}");
            }
            let role_note = self.role_note.as_deref().filter(|_| !self.acp.continued());
            let line = lock(&shared.store)
                .turn_prompt(thread, &message, role_note, &mut self.acp)
                .map_err(|error| {
                    let why = error
                        .get_ref()
                        .and_then(|e| e.downcast_ref::<poimen_providers::acp::PromptError>())
                        .map_or_else(|| "attachment unavailable".to_owned(), ToString::to_string);
                    failure(&format!("Message not sent: {why}."))
                })?;
            self.summary = None;
            self.role_note = None;
            self.lines.push(line);
        }
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(out) = &mut self.out {
            for line in self.lines.drain(..) {
                self.input_seq += 1;
                out.send(self.input_seq, line.as_bytes())?;
            }
        }
        Ok(())
    }
}

fn owner(shared: &Shared) -> MachineId {
    lock(&shared.registry).topology.machine().clone()
}

/// An agent that already runs does not need its program any more.
pub(super) fn installed(thread: &ThreadRecord, vendor: &VendorSpec) -> Result<(), &'static str> {
    if thread.agent || is_command_on_path(&vendor.command) {
        return Ok(());
    }
    Err("agent_not_found")
}

/// Only the user's own files decide what runs. The mode is the one that the
/// machine, the role and the conversation allow now.
fn agent(shared: &Shared, thread: &ThreadRecord, vendor: &str) -> Result<Agent, &'static str> {
    let limits = thread_limits(shared.cfg.owner_uid, thread)?;
    let vendor = limits.config.vendors.get(vendor).filter(|v| !v.disabled);
    let vendor = vendor.ok_or("unknown_vendor")?;
    let (effective, mode) = vendor.mode(thread.mode.map(level), limits.ceiling)?;
    installed(thread, vendor)?;
    let allowed = vendor.acp_modes.range(..=limits.ceiling);
    let account = thread_account(thread, &vendor.name)?;
    let require_claude_api = vendor.name == "claude-api-acp";
    if require_claude_api {
        let profile = account
            .as_ref()
            .and_then(|a| a.profile.as_deref())
            .ok_or("account_unisolated")?;
        poimen_config::accounts::check_profile(profile).map_err(|_| "account_unisolated")?;
    }
    let mut env = BTreeMap::new();
    if let Some(a) = &account
        && let Some((var, dir)) = poimen_config::accounts::account_env(a)?
    {
        env.insert(var.to_owned(), dir.display().to_string());
    }
    let allowed = allowed.map(|(_, mode)| mode.clone()).collect();
    let program = vendor.command.clone();
    let args = vendor.args.clone();
    let vendor_name = vendor.name.clone();
    let mode = mode.into();
    use poimen_config::accounts::Access;
    use poimen_providers::acp::NativeBilling;
    let billing = match (
        vendor_name.as_str(),
        account.as_ref().map(|a| (a.provider.as_str(), a.access)),
    ) {
        ("codex-acp", Some(("codex", Access::Subscription))) => {
            Some(NativeBilling::CodexSubscription)
        }
        ("codex-acp", Some(("codex", Access::ApiKey))) => Some(NativeBilling::CodexApi),
        ("codex-acp", Some(("codex", _))) => return Err("unsupported_billing"),
        ("claude-api-acp", Some(("claude", Access::Cloud))) => Some(NativeBilling::ClaudeCloud),
        ("claude-api-acp", Some(("claude", Access::ApiKey))) => Some(NativeBilling::ClaudeApi),
        ("claude-api-acp", _) => return Err("claude_api_account_required"),
        _ => None,
    };
    let role = thread.role.as_ref().map(|role| AcpRole {
        config: limits.config,
        role: role.clone(),
        vendor: vendor_name,
        ceiling: limits.ceiling,
    });
    Ok(Agent {
        billing,
        reviewed: thread.flow_ceiling.map(|_| limits.ceiling),
        deny_tools: effective == Some(poimen_config::PermissionCeiling::Deny),
        allowed,
        program,
        args,
        mode,
        account: account.map(|a| a.id),
        env,
        role,
    })
}

/// The registered accounts. A missing file means there are none.
pub(super) fn accounts() -> Result<Vec<poimen_config::accounts::Account>, &'static str> {
    let root = poimen_config::config_root(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
    .map_err(|_| "accounts_unreadable")?;
    poimen_config::accounts::load_accounts(&poimen_config::accounts::accounts_file(&root))
        .map_err(|_| "accounts_unreadable")
}

/// The account the agent of `vendor` runs with (#474). A thread keeps the one
/// recorded when its vendor was chosen; a new default never changes it. A
/// message that chooses the vendor (the first one or a handoff) resolves it.
/// A thread from before accounts existed keeps running without one.
pub(super) fn thread_account(
    thread: &ThreadRecord,
    vendor: &str,
) -> Result<Option<poimen_config::accounts::Account>, &'static str> {
    use poimen_config::accounts::{Access, chat_provider, pick};
    let choosing = thread.vendor.as_deref() != Some(vendor);
    let provider = chat_provider(vendor);
    let wanted = match &thread.account {
        Some((saved, id)) if chat_provider(saved) == provider => Some(id.as_str()),
        Some(_) if thread.vendor.is_none() => return Err("account_provider_mismatch"),
        _ if vendor == "claude-api-acp" => return Err("account_required"),
        _ if choosing => None,
        _ => return Ok(None),
    };
    let all = accounts()?;
    // Older releases stored the transport name for accounts created against a custom ACP vendor.
    let key = if wanted.is_some_and(|id| all.iter().any(|a| a.id == id && a.provider == vendor)) {
        vendor
    } else {
        provider
    };
    let chosen = pick(&all, key, wanted, Some(thread.resource.workspace.as_str()))?;
    if vendor == "claude-api-acp"
        && !chosen.is_some_and(|a| matches!(a.access, Access::ApiKey | Access::Cloud))
    {
        return Err("claude_api_account_required");
    }
    Ok(chosen.cloned())
}

/// The user has to fix these first. Until then the queue waits.
fn fixable(code: &str) -> bool {
    matches!(
        code,
        "unknown_role"
            | "mode_unavailable"
            | "mode_unclassified"
            | "agent_not_found"
            | "claude_api_account_required"
            | "claude_api_auth_required"
            | "account_provider_mismatch"
            | "account_unavailable"
            | "account_not_found"
            | "account_required"
            | "account_unisolated"
            | "accounts_unreadable"
    )
}

/// Whether the next message of the thread has an agent and a mode to run in.
pub(super) fn allowed(shared: &Shared, thread: &ThreadRecord) -> Result<(), &'static str> {
    let vendor = thread.vendor.as_deref().unwrap_or_default();
    match agent(shared, thread, vendor) {
        Err(code) if fixable(code) => Err(code),
        _ => Ok(()),
    }
}

/// Give an open agent the mode of the turn that is about to start. It is saved
/// before that turn, so a new daemon never sends its message in another mode.
fn fit(shared: &Shared, live: &Live, thread: Uuid, agent: &Agent) -> Result<(), &'static str> {
    let Some(talk) = live.get(&thread) else {
        return Ok(());
    };
    let mut talk = lock(talk);
    // Those belong to a turn that has already started.
    if talk.closing || talk.message.is_some() || talk.acp.in_turn() {
        return Ok(());
    }
    let mut acp = talk.acp.clone();
    if let Some(pin) = agent.reviewed {
        acp.restrict_flow(pin.as_str(), agent.deny_tools);
    }
    acp.allow(agent.allowed.clone());
    let line = acp.set_mode(&agent.mode).map_err(|_| "mode_unavailable")?;
    let state = talk.connection(&acp, line.as_slice());
    lock(&shared.store)
        .save_connection(thread, state.as_deref())
        .map_err(|e| e.code())?;
    talk.acp = acp;
    talk.lines.extend(line);
    // Without a process its reader ends the turn.
    let _ = talk.flush();
    Ok(())
}

pub(super) fn restoring(shared: &Shared, cwd: &std::path::Path) -> bool {
    let roots = lock(&shared.restoring);
    !roots.is_empty()
        && cwd
            .canonicalize()
            .map_or(true, |p| roots.iter().any(|root| p.starts_with(root)))
}

/// Whether a turn could start now. The agent that is being stopped has to be
/// gone first, also the one of a previous daemon.
fn free(shared: &Shared, live: &Live, thread: Uuid) -> Result<bool, &'static str> {
    if !lock(&shared.restoring).is_empty() {
        let cwd = lock(&shared.store)
            .thread(thread)
            .map_err(|e| e.code())?
            .cwd;
        if restoring(shared, &cwd) {
            return Err("busy");
        }
    }
    if let Some(talk) = live.get(&thread) {
        return Ok(!lock(talk).closing);
    }
    let thread = lock(&shared.store).thread(thread).map_err(|e| e.code())?;
    Ok(!thread.agent)
}

pub(super) fn check_text(text: &str) -> Result<(), &'static str> {
    match serde_json::to_vec(text).map_err(|_| "internal")?.len() {
        2 => Err("invalid_request"),
        size if size > MAX_MESSAGE => Err("message_too_large"),
        _ => Ok(()),
    }
}

mod handoff;
pub(super) use handoff::handoff;

/// Accept a message once. How its turn goes is in the events of the thread.
pub(super) fn send(
    shared: &Arc<Shared>,
    thread: Uuid,
    request: Uuid,
    text: &str,
    vendor: Option<&str>,
    files: Option<(&poimen_domain::access::ActorId, &[Uuid])>,
    scheduled: Option<&poimen_protocol::v2::threads::ThreadLimit>,
) -> Result<SentMessage, &'static str> {
    check_text(text)?;
    let owner = owner(shared);
    let record = {
        let store = lock(&shared.store);
        let old =
            store.sent_with_files(thread, request, text, files.map_or(&[][..], |(_, ids)| ids));
        if let Some(old) = old.map_err(|e| e.code())? {
            return Ok(old);
        }
        store.thread(thread).map_err(|e| e.code())?
    };
    let live = lock(&shared.conversations);
    // A handoff can finish after we read the first record or after the
    // scheduler read a due continuation. Never route either to another profile.
    let previous = record.vendor;
    let record = lock(&shared.store).thread(thread).map_err(|e| e.code())?;
    if record.vendor != previous || scheduled.is_some_and(|s| record.limit.as_ref() != Some(s)) {
        return Err("conflict");
    }
    let chosen = record.vendor.as_deref();
    let name = vendor.or(chosen).ok_or("vendor_required")?;
    if chosen.is_some_and(|old| old != name) {
        return Err("conflict");
    }
    let agent = agent(shared, &record, name)?;
    let free = free(shared, &live, thread)?;
    if free {
        fit(shared, &live, thread, &agent)?;
    }
    let (sent, started) = lock(&shared.store)
        .send_with_files(
            &owner,
            thread,
            request,
            text,
            vendor,
            free,
            shared.threads_quota,
            files,
            None,
            agent.account.as_deref(),
        )
        .map_err(|e| e.code())?;
    if started {
        run(shared, live, thread, text.into(), Ok(agent));
    }
    shared.control.signal();
    Ok(sent)
}

/// Send what waits, if it can go now.
pub(super) fn next(shared: &Arc<Shared>, thread: Uuid) {
    let live = lock(&shared.conversations);
    if free(shared, &live, thread) != Ok(true) {
        return;
    }
    let owner = owner(shared);
    let record = match lock(&shared.store).thread(thread) {
        Ok(record) if record.queued > 0 && !record.paused => record,
        _ => return,
    };
    let agent = agent(
        shared,
        &record,
        record.vendor.as_deref().unwrap_or_default(),
    );
    let ready = match &agent {
        Ok(agent) => fit(shared, &live, thread, agent),
        // Nothing goes to an agent whose limits are not known.
        Err(code) if fixable(code) || live.contains_key(&thread) => Err(*code),
        Err(_) => Ok(()),
    };
    if let Err(code) = ready {
        let _ = lock(&shared.store).pause_queue(&owner, thread, code);
        shared.control.signal();
        return;
    }
    // If it fails, the message stays in the queue.
    let text = lock(&shared.store).next_message(&owner, thread, shared.threads_quota);
    if let Ok(Some(text)) = text {
        run(shared, live, thread, text, agent);
    }
    shared.control.signal();
}

/// Give the message of a turn that has just started to its agent.
fn run(
    shared: &Arc<Shared>,
    mut live: MutexGuard<'_, Live>,
    thread: Uuid,
    message: String,
    agent: Result<Agent, &'static str>,
) {
    if let Some(talk) = live.get(&thread).cloned() {
        let turn = lock(&shared.store).active_turn(thread).ok().flatten();
        drop(live);
        let shared = shared.clone();
        let give = move || {
            let Some(turn) = turn else { return };
            checkpoint(&shared, thread, turn, "start");
            let live = lock(&shared.conversations);
            // Capture ran without the locks. A stop or restart may have replaced
            // this session or ended the turn while Git was running.
            if !live.get(&thread).is_some_and(|t| Arc::ptr_eq(t, &talk)) {
                return;
            }
            let mut talk = lock(&talk);
            if talk.closing || lock(&shared.store).active_turn(thread).ok().flatten() != Some(turn)
            {
                return;
            }
            talk.message = Some(message);
            if let Err(why) = talk.prepare(&shared, thread) {
                let owner = owner(&shared);
                let failed = lock(&shared.store)
                    .reject_prompt(&owner, thread, why)
                    .is_err();
                let session = talk.session;
                talk.closing = failed;
                drop(talk);
                drop(live);
                if failed {
                    close(
                        &shared,
                        thread,
                        session,
                        failure("The conversation could not be saved."),
                    );
                } else {
                    checkpoint(&shared, thread, turn, "end");
                    shared.control.signal();
                }
                return;
            }
            // Without a process its reader ends the turn.
            let _ = talk.flush();
        };
        if let Err(e) = thread::Builder::new().spawn(give) {
            eprintln!("poimen: cannot give a message to its agent: {e}");
        }
        return;
    }
    let cwd = lock(&shared.store).thread(thread).map(|t| t.cwd);
    let cwd = cwd.ok().and_then(|c| c.to_str().map(str::to_owned));
    let (mut agent, cwd) = match (agent, cwd) {
        (Ok(agent), Some(cwd)) => (agent, cwd),
        (Err(_), _) => {
            drop(live);
            let why = "The vendor of this conversation cannot be used. Check your configuration.";
            return close(shared, thread, None, failure(why));
        }
        _ => {
            drop(live);
            return close(shared, thread, None, failure(NOT_STARTED));
        }
    };
    let mut role_note = None;
    let mut bundle_dir = None;
    if let Some(spec) = agent.role.as_ref()
        && let Some(role) = spec.config.roles.get(&spec.role)
    {
        let config_root = poimen_config::config_root(
            std::env::var_os("XDG_CONFIG_HOME").as_deref(),
            std::env::var_os("HOME").as_deref(),
        )
        .ok();
        match crate::adapters::prepare_acp(
            &spec.config,
            role,
            &spec.vendor,
            spec.ceiling,
            &shared.cfg.runtime_dir,
            config_root.as_deref(),
            std::path::Path::new(&cwd),
            thread,
        ) {
            Ok(delivery) => {
                agent.env.extend(delivery.env);
                role_note = Some(delivery.role_note);
                bundle_dir = Some(delivery.directory);
            }
            Err(_) => {
                drop(live);
                return close(shared, thread, None, failure(NOT_STARTED));
            }
        }
    }
    // A thread goes on with its own provider session, or a fork with the one it
    // copies. Without that capability the agent reads a summary.
    let continuation = lock(&shared.store).continuation(thread).unwrap_or_default();
    let origin = match (continuation.resume, continuation.fork) {
        (Some(session), _) => Origin::Resume(session),
        (None, Some(session)) => Origin::Fork(session),
        (None, None) => Origin::New,
    };
    let (mut acp, first) = Acp::start_from(&cwd, &agent.mode, origin);
    let model = lock(&shared.store).flow_chat_model(thread);
    let Ok(model) = model else {
        drop(live);
        return close(shared, thread, None, Fault::Model.events());
    };
    if let Some(model) = model
        && acp.require_model(model).is_err()
    {
        drop(live);
        return close(shared, thread, None, Fault::Model.events());
    }
    if let Some(billing) = agent.billing {
        acp.require_billing(billing);
    }
    if let Some(pin) = agent.reviewed {
        acp.restrict_flow(pin.as_str(), agent.deny_tools);
    }
    acp.allow(agent.allowed.clone());
    if continuation.summary.is_some() {
        acp.summarise();
    }
    let talk = Arc::new(Mutex::new(Talk {
        acp,
        session: None,
        out: None,
        lines: vec![first],
        input_seq: 0,
        message: Some(message),
        closing: false,
        summary: continuation.summary,
        role_note,
    }));
    live.insert(thread, talk.clone());
    drop(live);
    let weak = Arc::downgrade(shared);
    let work = move || converse(&weak, thread, &cwd, &agent, &talk);
    if thread::Builder::new().spawn(work).is_err() {
        if let Some(dir) = bundle_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
        close(shared, thread, None, failure(NOT_STARTED));
    }
}

/// Ask the agent to stop `turn`. Repeating it only tells how it goes.
pub(super) fn interrupt(
    shared: &Shared,
    thread: Uuid,
    turn: Uuid,
) -> Result<SentMessage, &'static str> {
    let owner = owner(shared);
    let live = lock(&shared.conversations);
    let mut guard = live.get(&thread).map(|t| lock(t));
    let mut store = lock(&shared.store);
    let active = store.active_turn(thread).map_err(|e| e.code())? == Some(turn);
    let mut talk = guard.as_mut().filter(|_| active);
    let unsent = match &talk {
        Some(talk) => talk.message.is_some(),
        None => {
            store
                .undispatched_native_turn(thread)
                .map_err(|_| "internal")?
                == Some(turn)
        }
    };
    let next = talk.as_ref().map(|t| {
        let mut acp = t.acp.clone();
        let lines = acp.cancel();
        (t.connection(&acp, &lines), acp, lines)
    });
    let state = next.as_ref().and_then(|(state, ..)| state.as_deref());
    let sent = store
        .cancel_turn(&owner, thread, turn, unsent, state)
        .map_err(|e| e.code())?;
    drop(store);
    if let Some(talk) = &mut talk
        && let Some((_, acp, lines)) = next
    {
        talk.message = None;
        talk.acp = acp;
        talk.lines.extend(lines);
        // Without a process its reader ends the turn.
        let _ = talk.flush();
    }
    drop(guard);
    drop(live);
    shared.control.signal();
    Ok(sent)
}

/// Give the agent more text for `turn` while it works. It never becomes a
/// message of the queue.
pub(super) fn steer(
    shared: &Shared,
    thread: Uuid,
    turn: Uuid,
    request: Uuid,
    text: &str,
) -> Result<SentMessage, &'static str> {
    check_text(text)?;
    let owner = owner(shared);
    let live = lock(&shared.conversations);
    let mut talk = live.get(&thread).map(|t| lock(t));
    let mut store = lock(&shared.store);
    let old = store.sent_correction(thread, turn, request, text);
    if let Some(old) = old.map_err(|e| e.code())? {
        return Ok(old);
    }
    store.thread(thread).map_err(|e| e.code())?;
    // Without its agent the turn is about to end.
    let talk = talk.as_mut().ok_or("conflict")?;
    if talk.message.is_some() {
        return Err("not_ready");
    }
    if !talk.acp.steering() {
        return Err("steering_unsupported");
    }
    let mut acp = talk.acp.clone();
    let line = acp.steer(&format!("{STEER_ITEM}{request}"), text);
    let state = talk.connection(&acp, line.as_slice());
    let quota = shared.threads_quota;
    let sent = store
        .correct_turn(&owner, thread, turn, request, text, quota, state.as_deref())
        .map_err(|e| e.code())?;
    drop(store);
    talk.acp = acp;
    talk.lines.extend(line);
    // Without a process its reader ends the turn.
    let _ = talk.flush();
    shared.control.signal();
    Ok(sent)
}

/// Give the agent the first answer to what it asked, once it is saved.
pub(super) fn answer(
    shared: &Shared,
    thread: Uuid,
    request: Uuid,
    request_id: Uuid,
    answer: &RequestAnswer,
    by: &str,
) -> Result<ThreadRequest, ThreadError> {
    let owner = owner(shared);
    let live = lock(&shared.conversations);
    // The reader and an interruption also change the agent and the store
    // together, so what is pending here is what the agent waits for.
    let mut talk = live.get(&thread).map(|t| lock(t));
    let mut next = None;
    let (saved, first) = lock(&shared.store).answer_request(
        &owner,
        thread,
        request,
        request_id,
        answer,
        by,
        |saved| {
            let talk = talk.as_ref()?;
            let given = match answer {
                RequestAnswer::Form { content } => Some(content.clone().into()),
                _ => saved.decision.as_ref()?.option.clone().map(Into::into),
            };
            let mut acp = talk.acp.clone();
            let line = acp.answer(&saved.item, given.as_ref())?;
            let state = talk.connection(&acp, std::slice::from_ref(&line));
            next = Some((acp, line));
            state
        },
    )?;
    if first
        && let Some(talk) = &mut talk
        && let Some((acp, line)) = next
    {
        talk.acp = acp;
        talk.lines.push(line);
        // Without a process its reader ends the turn.
        let _ = talk.flush();
    }
    drop(talk);
    drop(live);
    shared.control.signal();
    Ok(saved)
}

/// Whether the agent of a thread takes corrections, once it is ready. `None`
/// without an agent. One that is starting counts, before the store knows it.
pub(super) fn steering(shared: &Shared, thread: Uuid) -> Option<bool> {
    let live = lock(&shared.conversations);
    live.get(&thread).map(|t| lock(t).acp.steering())
}

/// The mode that the open agent confirmed, as it calls it.
pub(super) fn mode(shared: &Shared, thread: Uuid) -> Option<String> {
    let live = lock(&shared.conversations);
    let talk = lock(live.get(&thread)?);
    talk.acp.mode().map(str::to_owned)
}

/// Stop the agent of a thread. It is gone when the thread has no `agent`.
pub(super) fn stop_agent(shared: &Arc<Shared>, thread: Uuid) -> Result<(), &'static str> {
    let active = lock(&shared.store).active_turn(thread);
    if let Some(turn) = active.map_err(|e| e.code())? {
        interrupt(shared, thread, turn)?;
    }
    let live = lock(&shared.conversations);
    let Some(talk) = live.get(&thread) else {
        return Ok(());
    };
    let mut talk = lock(talk);
    let session = talk.session.filter(|_| !talk.closing);
    leave(shared, thread, &mut talk).map_err(|e| e.code())?;
    drop(talk);
    drop(live);
    // Its reader does the rest. While it is starting, `converse` stops it.
    if let Some(id) = session {
        let shared = shared.clone();
        let work = move || stop(&shared, id);
        thread::Builder::new().spawn(work).map_err(|_| "internal")?;
    }
    Ok(())
}

/// The agent takes no more messages, and a new daemon does not go on with it.
fn leave(shared: &Shared, thread: Uuid, talk: &mut Talk) -> Result<(), ThreadError> {
    talk.closing = true;
    lock(&shared.store).forget_connection(thread)
}

const RESTARTED: &str = "Poimen restarted and could not go on with this turn. \
    Check what the agent did before you send the message again.";
const NOT_STARTED: &str = "The agent could not be started.";

fn converse(weak: &Weak<Shared>, thread: Uuid, cwd: &str, agent: &Agent, talk: &Mutex<Talk>) {
    let Some(shared) = weak.upgrade() else { return };
    let turn = lock(&shared.store).active_turn(thread);
    if let Ok(Some(turn)) = turn {
        checkpoint(&shared, thread, turn, "start");
    }
    let (session, started) = start(&shared, thread, cwd, agent, talk);
    let dir = session.map(|id| session_dir(&shared.cfg.runtime_dir, id));
    drop(shared);
    let closing = {
        let mut talk = lock(talk);
        talk.session = session;
        talk.closing
    };
    let why = match (started, session, dir) {
        _ if closing => Some(Fault::Ended.events()),
        (Ok(attempt), Some(id), Some(dir)) => {
            let open = || AgentChannel::open(&dir, id);
            listen(weak, thread, attempt, 1, talk, open)
        }
        (Err(text), ..) => Some(failure(text)),
        _ => Some(failure(NOT_STARTED)),
    };
    // Without a reason the daemon is ending. The next one finishes this.
    if let (Some(why), Some(shared)) = (why, weak.upgrade()) {
        close(&shared, thread, session, why);
    }
}

/// The session is returned as soon as there can be a process.
fn start(
    shared: &Shared,
    thread: Uuid,
    cwd: &str,
    agent: &Agent,
    talk: &Mutex<Talk>,
) -> (Option<SessionId>, Result<Uuid, &'static str>) {
    let workspace = match lock(&shared.store).thread(thread) {
        Ok(record) => record.resource.workspace.parse().ok(),
        Err(_) => None,
    };
    let Some(workspace) = workspace else {
        return (None, Err(NOT_STARTED));
    };
    let digest = format!("{:x}", Sha256::digest(thread.as_bytes()));
    let launch = match capacity::reserve(
        shared,
        capacity::Caller::Turn,
        None,
        &digest,
        shared.roles.request(None, false).for_workload(
            shared.governor.as_ref(),
            poimen_sdk::WorkloadClass::ToolWorker,
            None,
        ),
        Some(workspace),
        None,
    ) {
        Ok(launch) => launch,
        Err((ErrorCode::ResourceCapacity | ErrorCode::ResourceDenied, _)) => {
            return (None, Err("There is no memory available for the agent."));
        }
        Err(_) => return (None, Err(NOT_STARTED)),
    };
    let id = launch.id;
    // Before the process, so that a new daemon can always find it.
    let attempt = {
        let talk = lock(talk);
        let state = talk.connection(&talk.acp, &[]);
        lock(&shared.store).open_thread_attempt(thread, id, state.as_deref())
    };
    let Ok(attempt) = attempt else {
        launch.abandon(shared, "conversation unavailable");
        return (None, Err(NOT_STARTED));
    };
    let env = &agent.env;
    let (program, args) = (&agent.program, &agent.args);
    match start_reserved(
        shared,
        launch,
        program,
        args,
        Some(cwd),
        env,
        None,
        false,
        true,
    ) {
        ResponseBody::Created { .. } => (Some(id), Ok(attempt)),
        _ => (Some(id), Err(NOT_STARTED)),
    }
}

/// Read until the agent cannot be used any more, and say why. `None` when the
/// daemon ends. `seq` is the first frame that is not saved.
fn listen(
    weak: &Weak<Shared>,
    thread: Uuid,
    attempt: Uuid,
    mut seq: u64,
    talk: &Mutex<Talk>,
    open: impl Fn() -> io::Result<AgentChannel>,
) -> Option<Vec<AgentEvent>> {
    let ended = || Some(Fault::Ended.events());
    let (Ok(mut input), Ok(out)) = (open(), open()) else {
        return ended();
    };
    let mut started = {
        let mut talk = lock(talk);
        talk.out = Some(out);
        if let Err(why) = talk.prepare(weak.upgrade()?.as_ref(), thread) {
            return Some(why);
        }
        if talk.flush().is_err() {
            return ended();
        }
        talk.acp.started()
    };
    let limit = Instant::now() + START_LIMIT;
    loop {
        let wait = if started {
            READ_WAIT
        } else {
            limit.saturating_duration_since(Instant::now())
        };
        if wait.is_zero() {
            return Some(failure("The agent did not get ready in time."));
        }
        let line = match input.read(seq, wait.min(READ_WAIT)) {
            Ok(Received::Pending) if weak.strong_count() == 0 => return None,
            Ok(Received::Pending) => continue,
            Ok(Received::Frame { kind, data, .. }) => match kind {
                FrameKind::Complete => data,
                FrameKind::TooLarge => return Some(Fault::TooLarge.events()),
                FrameKind::Partial => return ended(),
            },
            Ok(Received::Ended) | Err(_) => return ended(),
        };
        let shared = weak.upgrade()?;
        let owner = owner(&shared);
        let mut talk = lock(talk);
        let step = match talk.acp.receive(&line) {
            Ok(step) => step,
            Err(fault) => return Some(fault.events()),
        };
        let over = step
            .events
            .iter()
            .any(|e| matches!(e, AgentEvent::EndTurn(_)));
        let ending = match over {
            true => lock(&shared.store).active_turn(thread).ok().flatten(),
            false => None,
        };
        let state = talk.connection(&talk.acp, &step.send);
        let saved = lock(&shared.store).apply_agent_frame(
            &owner,
            attempt,
            seq,
            step.events,
            state.as_deref(),
        );
        if saved.is_err() {
            return Some(failure("The conversation could not be saved."));
        }
        if over {
            let _ = shared.flow_wake.try_send(());
        }
        shared.control.signal();
        talk.lines.extend(step.send);
        started |= talk.acp.ready();
        if let Err(why) = talk.prepare(&shared, thread) {
            return Some(why);
        }
        if input.confirm(seq).is_err() || talk.flush().is_err() {
            return ended();
        }
        drop(talk);
        if over {
            // Before the next turn can start, so that it has its own changes.
            if let Some(turn) = ending {
                checkpoint(&shared, thread, turn, "end");
            }
            next(&shared, thread);
        }
        seq += 1;
    }
}

/// Stop the process first: until then the thread starts no other turn.
fn close(shared: &Arc<Shared>, thread: Uuid, session: Option<SessionId>, mut why: Vec<AgentEvent>) {
    if let Some(talk) = lock(&shared.conversations).get(&thread) {
        // If this fails, a new daemon finds the same fault.
        let mut talk = lock(talk);
        let _ = leave(shared, thread, &mut talk);
        if talk.acp.in_turn() && why == Fault::Ended.events() {
            why = Fault::Lost.events();
        }
    }
    if let Some(id) = session {
        stop(shared, id);
    }
    let owner = owner(shared);
    let mut live = lock(&shared.conversations);
    let ending = lock(&shared.store).active_turn(thread).ok().flatten();
    // If this fails, the next daemon repeats it.
    let _ = lock(&shared.store).interrupt_thread(&owner, thread, why);
    live.remove(&thread);
    drop(live);
    if let Some(turn) = ending {
        checkpoint(shared, thread, turn, "end");
    }
    shared.control.signal();
    // What came while the agent was closing.
    next(shared, thread);
}

fn stop(shared: &Shared, id: SessionId) {
    // An uncertain start or a survivor can need more than one attempt. After
    // these, the session stays in the list for the user.
    for _ in 0..40 {
        if matches!(handle_stop(shared, id), ResponseBody::Stopping { .. }) {
            break;
        }
        let reg = lock(&shared.registry);
        let entry = reg.sessions.get(&id);
        if entry.is_none_or(|e| e.session.state().is_final()) {
            break;
        }
        drop(reg);
        thread::sleep(Duration::from_millis(250));
    }
    // An agent that ended by itself leaves its holder waiting for a reader.
    let dir = session_dir(&shared.cfg.runtime_dir, id);
    if let Ok(mut channel) = AgentChannel::open(&dir, id) {
        let _ = channel.release();
    }
}

/// Go on with an agent if its state was saved. When its process is gone, the
/// reader ends the turn.
fn resume(shared: &Arc<Shared>, thread: Uuid, session: SessionId) -> bool {
    let store = lock(&shared.store);
    let (saved, message, record) = (
        store.saved_connection(thread),
        store.active_message(thread),
        store.thread(thread),
    );
    drop(store);
    let (Ok(Some((attempt, seq, state))), Ok(message)) = (saved, message) else {
        return false;
    };
    let Ok(mut connection) = serde_json::from_str::<Connection>(&state) else {
        return false;
    };
    let Ok(record) = record else {
        return false;
    };
    if record.flow_ceiling.is_some() {
        let Some(vendor) = record.vendor.as_deref() else {
            return false;
        };
        let Ok(agent) = agent(shared, &record, vendor) else {
            return false;
        };
        if connection.acp.reviewed_ceiling() != agent.reviewed.map(|pin| pin.as_str())
            || connection
                .acp
                .mode()
                .is_some_and(|mode| !agent.allowed.iter().any(|allowed| allowed == mode))
        {
            return false;
        }
        connection.acp.allow(agent.allowed);
    }
    // Without a turn in the agent, the message of this one never left.
    let message = message.filter(|_| !connection.acp.in_turn());
    let talk = Arc::new(Mutex::new(Talk {
        acp: connection.acp,
        session: Some(session),
        out: None,
        lines: connection.lines,
        input_seq: connection.input_seq,
        message,
        closing: false,
        summary: connection.summary,
        role_note: connection.role_note,
    }));
    // An answer can come before the agent is reached.
    lock(&shared.conversations).insert(thread, talk.clone());
    let dir = session_dir(&shared.cfg.runtime_dir, session);
    let weak = Arc::downgrade(shared);
    let work = move || {
        let open = || AgentChannel::open(&dir, session);
        let why = listen(&weak, thread, attempt, seq + 1, &talk, open);
        if let (Some(why), Some(shared)) = (why, weak.upgrade()) {
            close(&shared, thread, Some(session), why);
        }
    };
    if thread::Builder::new().spawn(work).is_err() {
        lock(&shared.conversations).remove(&thread);
        return false;
    }
    true
}

/// The scheduler owns admission for paused and running flows. Use the already-charged
/// message and its immutable grants when it admits a turn parked before its first process.
pub(super) fn dispatch_parked(shared: &Arc<Shared>, thread: Uuid, turn: Uuid) -> io::Result<()> {
    let live = lock(&shared.conversations);
    if live.contains_key(&thread) {
        return Ok(());
    }
    let store = lock(&shared.store);
    if store.undispatched_native_turn(thread)? != Some(turn) {
        return Ok(());
    }
    let record = store
        .thread(thread)
        .map_err(|e| io::Error::other(e.code()))?;
    let message = store
        .active_message(thread)
        .map_err(|e| io::Error::other(e.code()))?;
    drop(store);
    if let Some(message) = message {
        let agent = agent(
            shared,
            &record,
            record.vendor.as_deref().unwrap_or_default(),
        );
        run(shared, live, thread, message, agent);
    }
    Ok(())
}

/// Go on with the agents that a previous daemon left. One that was being
/// stopped, or without a state that can be read, is stopped here.
pub(super) fn recover(shared: &Arc<Shared>) -> io::Result<()> {
    let owner = owner(shared);
    let mut store = lock(&shared.store);
    let left = store
        .pause_queues(&owner)
        .and_then(|()| store.unfinished_threads())
        .map_err(|e| io::Error::other(e.code()))?;
    drop(store);
    let why = || failure(RESTARTED);
    let (running, idle): (Vec<_>, Vec<_>) = left.into_iter().partition(|(_, s)| s.is_some());
    for (thread, _) in idle {
        if lock(&shared.store)
            .undispatched_native_turn(thread)?
            .is_some()
        {
            continue;
        }
        close(shared, thread, None, why());
    }
    for (thread, session) in running {
        if session.is_some_and(|id| resume(shared, thread, id)) {
            continue;
        }
        let shared = shared.clone();
        thread::Builder::new().spawn(move || close(&shared, thread, session, why()))?;
    }
    Ok(())
}

/// Milliseconds since 1970 by the wall clock.
fn wall_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// The ID of the one message that goes on after the limit of `turn`: the same
/// after a restart, so the store never takes it twice. It is also the UID of its
/// turn, so it is a UUIDv7 of the time the limit ends.
fn continuation_id(thread: Uuid, turn: Uuid, at_ms: i64) -> Uuid {
    let digest = Sha256::digest(
        [
            thread.as_bytes(),
            turn.as_bytes(),
            b"after-limit".as_slice(),
        ]
        .concat(),
    );
    let mut random = [0u8; 10];
    random.copy_from_slice(&digest[..10]);
    uuid::Builder::from_unix_timestamp_millis(at_ms.max(0) as u64, &random).into_uuid()
}

/// Send what the operator scheduled after a usage limit (P69). It compares the
/// wall clock every second, so a change of the clock moves it but never sends
/// it twice.
pub(super) fn start_continuations(weak: Weak<Shared>) -> io::Result<()> {
    thread::Builder::new()
        .name("poimen-limits".into())
        .spawn(move || {
            loop {
                let Some(shared) = weak.upgrade() else { return };
                let now = wall_ms();
                let due = lock(&shared.store)
                    .due_continuations(now)
                    .unwrap_or_default();
                for (thread, limit) in due {
                    let message = limit.message.clone().unwrap_or_default();
                    let id = continuation_id(
                        thread,
                        limit.turn,
                        limit.resets_at_ms.unwrap_or(limit.seen_at_ms),
                    );
                    match send(&shared, thread, id, &message, None, None, Some(&limit)) {
                        Ok(_) => {
                            let _ = lock(&shared.store).continued_after_limit(thread, limit.turn);
                        }
                        // It cannot go any more: nothing is sent later by surprise.
                        Err("not_found" | "vendor_required" | "invalid_request") => {
                            let _ = lock(&shared.store).cancel_continuation(thread);
                        }
                        // Busy or full: try again on the next round.
                        Err(_) => {}
                    }
                    shared.control.signal();
                }
                let next = lock(&shared.store).next_continuation_ms().ok().flatten();
                drop(shared);
                // ponytail: one small query a second; wake on `thread_continue` if that ever costs.
                let wait = next.map_or(1_000, |at| (at - wall_ms()).clamp(200, 1_000));
                thread::sleep(Duration::from_millis(wait as u64));
            }
        })
        .map(|_| ())
}

#[cfg(test)]
mod continuation_tests {
    use super::*;

    #[test]
    fn the_continuation_of_one_limit_always_has_the_same_id() {
        let (thread, turn) = (Uuid::now_v7(), Uuid::now_v7());
        let id = continuation_id(thread, turn, 1_798_452_767_000);
        assert_eq!(id, continuation_id(thread, turn, 1_798_452_767_000));
        assert_ne!(
            id,
            continuation_id(thread, Uuid::now_v7(), 1_798_452_767_000)
        );
        assert_eq!(id.get_version(), Some(uuid::Version::SortRand));
    }
}
