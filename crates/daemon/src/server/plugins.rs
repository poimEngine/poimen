//! The plugins of this daemon (#178): which ones run, what they hear and what they ask to show.
//!
//! A plugin runs when the user file asks for it and the operator approved those same files. One
//! thread publishes the phase of every session as a `Session` resource and gives the changes to
//! the plugins, so a slow plugin never delays a client. Without plugins there are no processes
//! and the thread only compares phases in memory.
use super::{Shared, err, lock};
use crate::plugins::{Host, Limits, MAX_PENDING, Subscription};
use crate::watch::Reader;
use poimen_config::plugins::{Permission, Plugin, check, discover, set_enabled};
use poimen_domain::session::{SessionId, State as Phase};
use poimen_domain::topology::{MachineId, WorkspaceId};
use poimen_protocol::{ErrorCode, PluginInfo, PluginNotice, RequestBody, ResponseBody};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use std::time::{Duration, Instant};
use uuid::Uuid;

const TICK: Duration = Duration::from_millis(500);
/// How often to look for ended programs while a plugin listens.
const REFRESH: Duration = Duration::from_secs(1);
/// Notices kept in memory, and how many fit in one answer whatever they say.
const MAX_NOTICES: usize = 64;
const NOTICES_PER_ANSWER: usize = 32;

#[derive(Default)]
pub(super) struct Supervisor {
    state: Mutex<State>,
    /// The plugin processes, for the memory accounting.
    pub(super) pids: Arc<Mutex<BTreeSet<u32>>>,
}

// Lock order: this state, then the store. Never take it while holding the registry or the store.
#[derive(Default)]
struct State {
    running: BTreeMap<String, Running>,
    errors: BTreeMap<String, String>,
    notices: VecDeque<PluginNotice>,
    last: u64,
}

struct Running {
    host: Host,
    plugin: Plugin,
    fingerprint: String,
    // ponytail: one reader per workspace; share them if someone runs many plugins.
    feeds: BTreeMap<WorkspaceId, (Subscription, Reader)>,
}

type Published = BTreeMap<SessionId, (Uuid, &'static str)>;

fn phase(state: &Phase) -> &'static str {
    match state {
        Phase::Starting => "Starting",
        Phase::Running => "Running",
        Phase::Stopping => "Stopping",
        Phase::Exited(_) => "Exited",
        Phase::Terminated(_) => "Terminated",
        Phase::Failed => "Failed",
    }
}

fn root() -> Result<PathBuf, String> {
    poimen_config::config_root(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
    .map_err(|e| e.to_string())
}

/// The plugins that the user file turns on.
fn requested(shared: &Shared) -> Result<BTreeSet<String>, String> {
    let config = poimen_config::load(&root()?, None, shared.cfg.owner_uid)
        .map_err(|e| e.to_string())?
        .config;
    let on = config.plugins.into_iter().filter(|(_, on)| *on);
    Ok(on.map(|(id, _)| id).collect())
}

pub(super) fn start(weak: Weak<Shared>) -> io::Result<()> {
    thread::Builder::new().spawn(move || {
        let Some(shared) = weak.upgrade() else { return };
        let wanted = match poimen_config::safe_mode() {
            true => Ok(BTreeSet::new()),
            false => requested(&shared),
        };
        let ids = wanted.unwrap_or_else(|e| {
            eprintln!("poimen plugins not started: {e}");
            BTreeSet::new()
        });
        for id in ids {
            let mut state = lock(&shared.plugins.state);
            if let Err(e) = reload(&shared, &mut state, &id) {
                eprintln!("poimen plugin {id} not started: {e}");
                state.errors.insert(id, e);
            }
        }
        let mut published = resume(&shared);
        drop(shared);
        let mut refresh = Instant::now();
        loop {
            let Some(shared) = weak.upgrade() else { break };
            tick(&shared, &mut published, &mut refresh);
            drop(shared);
            thread::sleep(TICK);
        }
    })?;
    Ok(())
}

/// The resources of the sessions that are still here. The others belong to sessions that ended
/// while no daemon was running, and go away.
fn resume(shared: &Shared) -> Published {
    let mut known = Published::new();
    let rows = lock(&shared.store).published_sessions();
    for (uid, name, _) in rows.unwrap_or_default() {
        let id = name.parse::<SessionId>().ok();
        match id.filter(|id| lock(&shared.registry).sessions.contains_key(id)) {
            // The phase is compared again on the first tick.
            Some(id) => {
                known.insert(id, (uid, ""));
            }
            None => {
                let _ = lock(&shared.store).forget_session(uid);
            }
        }
    }
    known
}

/// Whether the program of a session that counts as running is no longer there. Asking the holder
/// instead makes it measure the memory of the session, which reads every process of the machine.
fn over(entry: &super::SessionEntry) -> bool {
    let Some(pid) = entry
        .child_pid
        .filter(|_| !entry.session.state().is_final())
    else {
        return false;
    };
    poimen_local::process_gone(pid) || poimen_local::process_birth(pid).ok() != entry.child_birth
}

fn tick(shared: &Shared, published: &mut Published, refresh: &mut Instant) {
    let due = *refresh <= Instant::now() && !lock(&shared.plugins.state).running.is_empty();
    let mut ended = false;
    let now: Vec<_> = lock(&shared.registry)
        .sessions
        .iter()
        .filter_map(|(&id, e)| {
            let workspace = e.topology.as_ref()?.workspace;
            ended |= due && over(e);
            Some((id, workspace, phase(e.session.state())))
        })
        .collect();
    // Follow a workspace before publishing in it, or its first change would be part of the list.
    let listening = {
        let mut state = lock(&shared.plugins.state);
        let workspaces: BTreeSet<_> = now.iter().map(|(_, ws, _)| *ws).collect();
        for running in state.running.values_mut() {
            running.follow(shared, &workspaces);
        }
        !state.running.is_empty()
    };
    if due {
        *refresh = Instant::now() + REFRESH;
        if ended {
            let _ = shared.refresh.try_send(());
        }
    }
    let mut changed = false;
    for (id, workspace, phase) in now {
        let known = published.get(&id).copied();
        if known.is_some_and(|(_, p)| p == phase) {
            continue;
        }
        let uid = known.map(|(uid, _)| uid);
        let done = lock(&shared.store).publish_session(uid, id, workspace, phase);
        // A failed write is tried again on the next tick.
        if let Ok(uid) = done {
            published.insert(id, (uid, phase));
            changed = true;
        }
    }
    if changed {
        shared.control.signal();
    }
    if listening {
        // One event per plugin and turn, so that a request can get in between.
        while deliver(&mut lock(&shared.plugins.state), published) {}
        sync_pids(shared, &lock(&shared.plugins.state));
    }
}

impl Running {
    fn follow(&mut self, shared: &Shared, workspaces: &BTreeSet<WorkspaceId>) {
        for &ws in workspaces {
            if self.feeds.contains_key(&ws) {
                continue;
            }
            let origin = MachineId::local();
            let sub = Subscription::new(&self.plugin, origin.as_str(), &ws.to_string());
            let Some(sub) = sub else { return };
            if let Ok(reader) = lock(&shared.store).watch_reader(sub.scope().clone()) {
                self.feeds.insert(ws, (sub, reader));
            }
        }
        self.read();
    }

    fn read(&mut self) {
        for (sub, reader) in self.feeds.values_mut() {
            // An error is tried again on the next tick. The bound only matters if someone writes
            // faster than this reads.
            for _ in 0..16 * MAX_PENDING {
                if !matches!(sub.poll(reader), Ok(true)) {
                    break;
                }
            }
        }
    }
}

/// Give at most one event to each plugin. `false` means that nothing is waiting.
fn deliver(state: &mut State, published: &Published) -> bool {
    let mut failed = Vec::new();
    let mut more = false;
    for (id, running) in &mut state.running {
        running.read();
        let next = running.feeds.values_mut().find(|(s, _)| s.pending() > 0);
        let result = match next {
            Some((sub, _)) => {
                more = true;
                let session = sub.next_uid().and_then(|uid| {
                    let known = published.iter().find(|(_, (u, _))| u.to_string() == uid);
                    known.map(|(&session, _)| session)
                });
                sub.deliver(&mut running.host).map(|text| (session, text))
            }
            None => match running.host.check() {
                Some(failure) => Err(failure.clone()),
                None => continue,
            },
        };
        match result {
            Ok((Some(session), Some(text))) => {
                state.last += 1;
                state.notices.push_back(PluginNotice {
                    seq: state.last,
                    plugin: id.clone(),
                    session,
                    text,
                });
                if state.notices.len() > MAX_NOTICES {
                    state.notices.pop_front();
                }
            }
            Ok(_) => {}
            Err(e) => failed.push((id.clone(), e.to_string())),
        }
    }
    for (id, e) in failed {
        eprintln!("poimen plugin {id} stopped: {e}");
        state.running.remove(&id);
        state.errors.insert(id, e);
    }
    more
}

fn sync_pids(shared: &Shared, state: &State) {
    *lock(&shared.plugins.pids) = state.running.values().map(|r| r.host.pid()).collect();
}

/// Start these files. The caller has checked the approval.
fn launch(shared: &Shared, plugin: Plugin, fingerprint: String) -> Result<Running, String> {
    if poimen_config::safe_mode() {
        return Err("the daemon runs in safe mode, without plugins".into());
    }
    let host = Host::start(&shared.cfg.holder_program, &plugin, Limits::default())
        .map_err(|e| e.to_string())?;
    Ok(Running {
        host,
        plugin,
        fingerprint,
        feeds: BTreeMap::new(),
    })
}

fn install(shared: &Shared, state: &mut State, running: Running) {
    let id = running.plugin.id.clone();
    state.errors.remove(&id);
    state.running.insert(id, running);
    sync_pids(shared, state);
}

/// Read the files once and run exactly those bytes, if they are approved. On any error the
/// running version, which is approved too, stays.
fn reload(shared: &Shared, state: &mut State, id: &str) -> Result<(), String> {
    let plugin = check(&root()?, id, shared.cfg.owner_uid).map_err(|e| e.to_string())?;
    if !requested(shared)?.contains(id) {
        return Err("it is off in the user file".into());
    }
    let fingerprint = plugin.fingerprint();
    let approved = lock(&shared.store)
        .plugin_approval(id)
        .map_err(|e| e.to_string())?;
    if approved.as_ref() != Some(&fingerprint) {
        return Err("these files are not approved".into());
    }
    let running = launch(shared, plugin, fingerprint)?;
    install(shared, state, running);
    Ok(())
}

fn permissions(plugin: &Plugin) -> Vec<String> {
    let names = plugin.permissions.iter().copied().map(Permission::as_str);
    names.map(str::to_owned).collect()
}

fn enable(shared: &Shared, state: &mut State, id: &str, reviewed: &str) -> Result<(), String> {
    let root = root()?;
    let plugin = check(&root, id, shared.cfg.owner_uid).map_err(|e| e.to_string())?;
    let fingerprint = plugin.fingerprint();
    if fingerprint != reviewed {
        return Err("the files changed since they were reviewed; review them again".into());
    }
    let permissions = permissions(&plugin).join(",");
    let running = launch(shared, plugin, fingerprint)?;
    set_enabled(&root, id, true).map_err(|e| format!("cannot change the user file: {e}"))?;
    lock(&shared.store)
        .approve_plugin(id, reviewed, &permissions)
        .map_err(|e| e.to_string())?;
    eprintln!("poimen plugin {id} approved fingerprint={reviewed}");
    install(shared, state, running);
    Ok(())
}

/// Stopping and revoking come first and do not depend on any file.
fn disable(shared: &Shared, state: &mut State, id: &str) -> Result<(), String> {
    state.running.remove(id);
    sync_pids(shared, state);
    state.notices.retain(|n| n.plugin != id);
    state.errors.remove(id);
    lock(&shared.store)
        .revoke_plugin(id)
        .map_err(|e| format!("it is stopped, but the approval is still there: {e}"))?;
    eprintln!("poimen plugin {id} revoked");
    let off = match requested(shared) {
        Ok(ids) if !ids.contains(id) => Ok(()),
        _ => root().and_then(|r| set_enabled(&r, id, false).map_err(|e| e.to_string())),
    };
    if let Err(e) = off {
        let text = format!("stopped and revoked, but the user file was not changed: {e}");
        state.errors.insert(id.to_owned(), short(&text));
    }
    Ok(())
}

fn short(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    line.chars().filter(|c| !c.is_control()).take(256).collect()
}

fn list(shared: &Shared, state: &State) -> Result<Vec<PluginInfo>, String> {
    let mut found = discover(&root()?, shared.cfg.owner_uid).map_err(|e| e.to_string())?;
    let (requested, broken) = match requested(shared) {
        Ok(ids) => (ids, None),
        Err(e) => (BTreeSet::new(), Some(short(&e))),
    };
    let mut ids: BTreeSet<String> = found.keys().cloned().collect();
    ids.extend(requested.iter().cloned());
    ids.extend(state.running.keys().cloned());
    ids.extend(state.errors.keys().cloned());
    let mut rows = Vec::new();
    for id in ids {
        let (plugin, invalid) = match found.remove(&id) {
            Some(Ok(plugin)) => (Some(plugin), None),
            Some(Err(e)) => (None, Some(short(&e.to_string()))),
            None => (None, Some("its files are missing".into())),
        };
        let fingerprint = plugin.as_ref().map(Plugin::fingerprint);
        let approval = lock(&shared.store)
            .plugin_approval(&id)
            .map_err(|e| e.to_string())?;
        rows.push(PluginInfo {
            version: plugin.as_ref().map(|p| p.version.clone()),
            permissions: plugin.as_ref().map(permissions).unwrap_or_default(),
            enabled: requested.contains(&id),
            approved: fingerprint.is_some() && approval == fingerprint,
            running: state.running.get(&id).map(|r| r.fingerprint.clone()),
            error: state
                .errors
                .get(&id)
                .map(|e| short(e))
                .or(invalid)
                .or_else(|| broken.clone()),
            fingerprint,
            id,
        });
    }
    Ok(rows)
}

pub(super) fn handle(shared: &Shared, request: RequestBody) -> ResponseBody {
    let mut state = lock(&shared.plugins.state);
    let done = match request {
        RequestBody::PluginEnable {
            plugin: id,
            fingerprint,
        } => enable(shared, &mut state, &id, &fingerprint),
        RequestBody::PluginDisable { plugin: id } => match poimen_config::validate_slug(&id) {
            Ok(()) => disable(shared, &mut state, &id),
            Err(e) => Err(e),
        },
        RequestBody::PluginReload { plugin: id } => {
            let done = reload(shared, &mut state, &id);
            if let (Err(e), true) = (&done, state.running.contains_key(&id)) {
                state.errors.insert(id, format!("last reload failed: {e}"));
            }
            done
        }
        RequestBody::PluginNotices { after } => {
            let newer = state.notices.iter().filter(|n| n.seq > after);
            return ResponseBody::PluginNotices {
                notices: newer.take(NOTICES_PER_ANSWER).cloned().collect(),
                last: state.last,
            };
        }
        _ => Ok(()),
    };
    match done.and_then(|()| list(shared, &state)) {
        Ok(rows) => ResponseBody::Plugins { rows },
        Err(e) => err(ErrorCode::InvalidState, short(&e)),
    }
}
