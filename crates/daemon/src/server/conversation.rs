//! Turns of a conversation: one agent process on pipes for each thread that is
//! in use. What the agent says is saved before it is confirmed or answered.
use super::{Shared, capacity, handle_stop, lock, start_reserved};
use crate::agent_channel::{AgentChannel, Received};
use crate::transport::session_dir;
use poimen_config::VendorSpec;
use poimen_domain::session::SessionId;
use poimen_domain::thread::AgentEvent;
use poimen_domain::topology::MachineId;
use poimen_protocol::holder::{FrameKind, MAX_INPUT_FRAME_BYTES};
use poimen_protocol::{ErrorCode, ResponseBody};
use poimen_providers::acp::{Acp, Fault, failure};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use std::time::{Duration, Instant};
use uuid::Uuid;

/// From the start of the process until it accepts a message.
const START_LIMIT: Duration = Duration::from_secs(60);
const READ_WAIT: Duration = Duration::from_secs(30);

pub(super) type Live = BTreeMap<Uuid, Arc<Mutex<Talk>>>;

#[derive(Clone, PartialEq, Eq)]
struct Agent {
    program: String,
    args: Vec<String>,
    mode: String,
}

/// Locked after `Shared::conversations` and before the store.
pub(super) struct Talk {
    agent: Agent,
    acp: Acp,
    /// Present once the process runs.
    out: Option<AgentChannel>,
    lines: Vec<String>,
    input_seq: u64,
    /// The message of the active turn, until the agent can take it.
    message: Option<String>,
}

impl Talk {
    fn flush(&mut self) -> io::Result<()> {
        if self.acp.ready()
            && let Some(message) = self.message.take()
        {
            self.lines.extend(self.acp.prompt(&message));
        }
        if let Some(out) = &mut self.out {
            for line in self.lines.drain(..) {
                self.input_seq += 1;
                out.send(self.input_seq, line.as_bytes())?;
            }
        }
        Ok(())
    }
}

/// Starts turns from inside the daemon process.
pub struct Conversations(Weak<Shared>);

impl Conversations {
    pub(super) fn new(shared: &Arc<Shared>) -> Self {
        Self(Arc::downgrade(shared))
    }

    /// Accept a turn. How it goes is in the events of the thread.
    pub fn send(
        &self,
        thread: Uuid,
        turn: Uuid,
        message: &str,
        vendor: &VendorSpec,
    ) -> Result<(), &'static str> {
        send(
            &self.0.upgrade().ok_or("internal")?,
            thread,
            turn,
            message,
            vendor,
        )
    }

    /// Ask the agent to stop its turn. `false` when it has no message to stop.
    pub fn cancel(&self, thread: Uuid) -> bool {
        let Some(shared) = self.0.upgrade() else {
            return false;
        };
        let talk = lock(&shared.conversations).get(&thread).cloned();
        let Some(talk) = talk else { return false };
        let mut talk = lock(&talk);
        let line = talk.acp.cancel();
        let asked = line.is_some();
        talk.lines.extend(line);
        // Without a process its reader ends the turn.
        let _ = talk.flush();
        asked
    }
}

fn owner(shared: &Shared) -> MachineId {
    lock(&shared.registry).topology.machine().clone()
}

fn send(
    shared: &Arc<Shared>,
    thread: Uuid,
    turn: Uuid,
    message: &str,
    vendor: &VendorSpec,
) -> Result<(), &'static str> {
    let agent = Agent {
        program: vendor.command.clone(),
        args: vendor.args.clone(),
        mode: vendor.acp_mode.clone().ok_or("not_structured")?,
    };
    let size = serde_json::to_vec(message).map_err(|_| "internal")?.len();
    if size > MAX_INPUT_FRAME_BYTES - 4096 {
        return Err("message_too_large");
    }
    let owner = owner(shared);
    let mut live = lock(&shared.conversations);
    let old = live.get(&thread).cloned();
    if old.as_ref().is_some_and(|talk| lock(talk).agent != agent) {
        return Err("conflict");
    }
    let mut store = lock(&shared.store);
    // The agent of a previous daemon is still being stopped.
    let unfinished = store.unfinished_threads().map_err(|e| e.code())?;
    if old.is_none() && unfinished.iter().any(|(uid, _)| *uid == thread) {
        return Err("conflict");
    }
    let cwd = store.thread(thread).map_err(|e| e.code())?.cwd;
    let cwd = cwd.to_str().ok_or("invalid_cwd")?.to_owned();
    store
        .begin_turn(&owner, thread, turn, message, shared.threads_quota)
        .map_err(|e| e.code())?;
    drop(store);
    shared.control.signal();
    if let Some(talk) = old {
        let mut talk = lock(&talk);
        talk.message = Some(message.into());
        // Without a process its reader ends the turn.
        let _ = talk.flush();
        return Ok(());
    }
    let (acp, first) = Acp::start(&cwd, &agent.mode);
    let talk = Arc::new(Mutex::new(Talk {
        agent: agent.clone(),
        acp,
        out: None,
        lines: vec![first],
        input_seq: 0,
        message: Some(message.into()),
    }));
    live.insert(thread, talk.clone());
    drop(live);
    let weak = Arc::downgrade(shared);
    let work = move || converse(&weak, thread, &cwd, &agent, &talk);
    if thread::Builder::new().spawn(work).is_err() {
        close(shared, thread, None, failure(NOT_STARTED));
    }
    Ok(())
}

const NOT_STARTED: &str = "The agent could not be started.";

fn converse(weak: &Weak<Shared>, thread: Uuid, cwd: &str, agent: &Agent, talk: &Mutex<Talk>) {
    let Some(shared) = weak.upgrade() else { return };
    let (session, started) = start(&shared, thread, cwd, agent);
    let dir = session.map(|id| session_dir(&shared.cfg.runtime_dir, id));
    drop(shared);
    let why = match (started, session, dir) {
        (Ok(attempt), Some(id), Some(dir)) => {
            let open = || AgentChannel::open(&dir, id);
            let listening = open().and_then(|input| Ok((input, open()?)));
            match listening {
                Ok((input, out)) => {
                    lock(talk).out = Some(out);
                    listen(weak, attempt, talk, input)
                }
                Err(_) => Some(Fault::Ended.events()),
            }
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
        shared.roles.request(None, false),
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
    let attempt = lock(&shared.store).open_thread_attempt(thread, id);
    let Ok(attempt) = attempt else {
        launch.abandon(shared, "conversation unavailable");
        return (None, Err(NOT_STARTED));
    };
    let env = BTreeMap::new();
    let (program, args) = (&agent.program, &agent.args);
    match start_reserved(
        shared,
        launch,
        program,
        args,
        Some(cwd),
        &env,
        None,
        false,
        true,
    ) {
        ResponseBody::Created { .. } => (Some(id), Ok(attempt)),
        _ => (Some(id), Err(NOT_STARTED)),
    }
}

/// Read until the agent cannot be used any more, and say why. `None` when the
/// daemon ends.
fn listen(
    weak: &Weak<Shared>,
    attempt: Uuid,
    talk: &Mutex<Talk>,
    mut input: AgentChannel,
) -> Option<Vec<AgentEvent>> {
    let ended = || Some(Fault::Ended.events());
    if lock(talk).flush().is_err() {
        return ended();
    }
    let limit = Instant::now() + START_LIMIT;
    let mut started = false;
    let mut seq = 1;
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
        let saved = lock(&shared.store).apply_agent_frame(&owner, attempt, seq, step.events);
        if saved.is_err() {
            return Some(failure("The conversation could not be saved."));
        }
        shared.control.signal();
        talk.lines.extend(step.send);
        started |= talk.acp.ready();
        if input.confirm(seq).is_err() || talk.flush().is_err() {
            return ended();
        }
        seq += 1;
    }
}

/// Stop the process first: until then the thread accepts no other turn.
fn close(shared: &Shared, thread: Uuid, session: Option<SessionId>, why: Vec<AgentEvent>) {
    if let Some(id) = session {
        stop(shared, id);
    }
    let owner = owner(shared);
    let mut live = lock(&shared.conversations);
    // If this fails, the next daemon repeats it.
    let _ = lock(&shared.store).interrupt_thread(&owner, thread, why);
    live.remove(&thread);
    drop(live);
    shared.control.signal();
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

/// Finish what a previous daemon left. Its agents are stopped: what they were
/// asked and what they already did is not known here.
pub(super) fn recover(shared: &Arc<Shared>) -> io::Result<()> {
    let left = lock(&shared.store)
        .unfinished_threads()
        .map_err(|e| io::Error::other(e.code()))?;
    let why = || failure("Poimen restarted during this turn.");
    let (running, idle): (Vec<_>, Vec<_>) = left.into_iter().partition(|(_, s)| s.is_some());
    for (thread, _) in idle {
        close(shared, thread, None, why());
    }
    for (thread, session) in running {
        let shared = shared.clone();
        thread::Builder::new().spawn(move || close(&shared, thread, session, why()))?;
    }
    Ok(())
}
