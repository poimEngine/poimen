//! The network this machine belongs to (#241): creating it, inviting, joining, removing, and
//! keeping every peer's list current. The rules live in `poimen_net::membership`; this module adds
//! what they leave out: persistence, the live peer list of the link, and the messages that carry
//! lists between machines.
//!
//! A machine is in one of four states: in no network, the authority of one, a member of one, or
//! waiting for the authority to answer a join. The state is saved after every change and its signed
//! lists are checked again when it is loaded.
use crate::net::iroh_transport::SecretKey;
use crate::net::membership::{
    Authority, AuthorityState, Invitation, JoinError, Registry, Reject, Signed, pairing_code,
};
use crate::net::{Frame, Net};
use poimen_protocol::peer::{PeerMessage, Rejection};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub type Persist = Box<dyn Fn(&str) -> io::Result<()> + Send + Sync>;

/// A machine with no signal for this long is `unknown`, and for [`OFFLINE_AFTER`] `offline` (A25).
pub const UNKNOWN_AFTER: Duration = Duration::from_secs(75);
pub const OFFLINE_AFTER: Duration = Duration::from_secs(300);
/// How long a machine that wants to join waits for an answer before it asks again.
const ASK_AGAIN: Duration = Duration::from_secs(5);

/// What a machine tells its peers about itself: load and nothing else.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Metrics {
    pub sessions: u32,
    pub mem_total_mib: u64,
    pub mem_available_mib: u64,
}

impl Metrics {
    /// Total and available memory. A machine that could not measure it says zero, and more free
    /// than there is makes no sense: neither is a figure anyone should count on.
    pub fn memory_mib(&self) -> Option<(u64, u64)> {
        (self.mem_total_mib > 0 && self.mem_available_mib <= self.mem_total_mib)
            .then_some((self.mem_total_mib, self.mem_available_mib))
    }
}

pub type Sample = Box<dyn Fn() -> Metrics + Send + Sync>;

/// How many requests to join may wait for a person at once.
const MAX_PENDING: usize = 16;

/// A machine that asked to join with an open invitation and waits for a person to approve it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingJoin {
    pub member: String,
    pub code: String,
    token: String,
    at: std::time::Instant,
}

/// One other machine of the network: whether it is alive, how it is reached and its last sample.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FleetRow {
    pub id: String,
    pub presence: &'static str,
    pub age: Option<Duration>,
    pub metrics: Option<Metrics>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "snake_case")]
enum Saved {
    Authority {
        state: AuthorityState,
        /// Where each member was last reachable (relays and socket addresses), so a restart with
        /// another relay list still reaches them and announces the new route (#426).
        #[serde(default)]
        peer_hints: BTreeMap<String, Vec<String>>,
        /// Non-zero epoch where conflicting signed membership lists were observed (A25/P27).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        conflict_epoch: Option<u64>,
    },
    Member {
        registry: Registry,
        /// Where the authority was last reachable, kept alongside `peer_hints` for older binaries.
        #[serde(default)]
        hints: Vec<String>,
        /// Where each member was last reachable (relays and socket addresses), so a restart with
        /// another relay list still reaches them and announces the new route (#426).
        #[serde(default)]
        peer_hints: BTreeMap<String, Vec<String>>,
        /// Non-zero epoch where conflicting signed membership lists were observed (A25/P27).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        conflict_epoch: Option<u64>,
    },
    /// This machine was removed: it keeps the list that says so and talks to nobody.
    Removed { registry: Registry },
}

enum Role {
    None,
    Authority(Authority),
    Member(Registry),
    Removed(Registry),
    /// An invitation was used and the authority has not answered yet.
    Joining(Invitation),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub role: &'static str,
    pub network_id: Option<String>,
    pub epoch: u64,
    pub authority: Option<String>,
    pub members: Vec<String>,
    pub conflict_epoch: Option<u64>,
}

pub type ConflictHook = Box<dyn Fn(u64) + Send + Sync>;

pub struct Network {
    me: String,
    key: [u8; 32],
    relays: Vec<String>,
    role: Mutex<Role>,
    changed: Condvar,
    persist: Persist,
    link: OnceLock<(Arc<Net>, Vec<String>)>,
    peer_hints: Mutex<BTreeMap<String, Vec<String>>>,
    /// Under the role lock, retry unsaved routes on the next valid announcement.
    routes_dirty: AtomicBool,
    /// Persisted epoch where conflicting authority-signed membership lists were seen (A25/P27).
    conflict_epoch: Mutex<Option<u64>>,
    on_conflict: OnceLock<ConflictHook>,
    pending: Mutex<Vec<PendingJoin>>,
    refusal: Mutex<Option<String>>,
    /// The authority has our request and a person there must decide: asking again adds nothing.
    held: AtomicBool,
    /// Held while the pairing door is being opened or someone at it is being answered, so that a
    /// heartbeat does not shut it halfway.
    door: Mutex<()>,
    fleet: Mutex<std::collections::HashMap<String, (std::time::Instant, Metrics)>>,
    sample: OnceLock<Sample>,
    backoff: Mutex<std::collections::HashMap<String, (std::time::Instant, u32)>>,
}

/// How long to leave a machine alone after a failed send: starts at 5 s so failover to a backup
/// relay recovers well within 60 s (P27), then grows exponentially up to 10 minutes.
fn backoff_for(failures: u32) -> Duration {
    let secs = match failures {
        0 => 5,
        1 => 15,
        2 => 30,
        3 => 60,
        4 => 120,
        5 => 300,
        _ => 600,
    };
    Duration::from_secs(secs)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn other(message: impl std::fmt::Display) -> io::Error {
    io::Error::other(message.to_string())
}

impl PendingJoin {
    pub fn at_age(&self) -> Duration {
        self.at.elapsed()
    }
}

/// Where a peer says it can be reached, keeping only what is safe to dial: up to four well
/// formed `https` relay URLs and up to eight socket addresses. Junk and duplicates are dropped.
fn usable_hints(relays: Vec<String>, addresses: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    let mut relay_count = 0;
    for r in relays {
        if relay_count >= 4 {
            break;
        }
        if r.starts_with("https://")
            && r.len() <= 256
            && !r.chars().any(char::is_whitespace)
            && !out.contains(&r)
        {
            out.push(r);
            relay_count += 1;
        }
    }
    let mut addr_count = 0;
    for a in addresses {
        if addr_count >= 8 {
            break;
        }
        if a.parse::<std::net::SocketAddr>().is_ok() && !out.contains(&a) {
            out.push(a);
            addr_count += 1;
        }
    }
    out
}

/// Filter a mixed list of saved hints with the same rules as [`usable_hints`].
fn sanitize_hints(entries: Vec<String>) -> Vec<String> {
    let mut relays = Vec::new();
    let mut addresses = Vec::new();
    for entry in entries {
        if entry.starts_with("https://") {
            relays.push(entry);
        } else {
            addresses.push(entry);
        }
    }
    usable_hints(relays, addresses)
}

/// Keep only safe hints belonging to current peers.
fn sanitize_peer_hints(
    raw: BTreeMap<String, Vec<String>>,
    peers: &[String],
) -> BTreeMap<String, Vec<String>> {
    let mut out = BTreeMap::new();
    for (peer, entries) in raw {
        if !peers.iter().any(|p| p == &peer) {
            continue;
        }
        let clean = sanitize_hints(entries);
        if !clean.is_empty() {
            out.insert(peer, clean);
        }
    }
    out
}

fn role_peers(role: &Role, me: &str) -> Vec<String> {
    match role {
        Role::Authority(a) => a.members().into_iter().filter(|m| m != me).collect(),
        Role::Member(r) => r.members().iter().filter(|m| *m != me).cloned().collect(),
        Role::None | Role::Joining(_) | Role::Removed(_) => vec![],
    }
}

impl Network {
    /// Load the saved state (checking its signatures again) or start in no network.
    pub fn open(
        key: SecretKey,
        saved: Option<&str>,
        relays: Vec<String>,
        persist: Persist,
    ) -> io::Result<Arc<Self>> {
        let me = key.public().to_string();
        let mut peer_hints = BTreeMap::new();
        let mut conflict_epoch = None;
        let role = match saved {
            None => Role::None,
            Some(text) => match serde_json::from_str::<Saved>(text).map_err(other)? {
                Saved::Authority {
                    state,
                    peer_hints: saved_hints,
                    conflict_epoch: saved_conflict,
                } => {
                    let authority =
                        Authority::restore(SecretKey::from_bytes(&key.to_bytes()), state)
                            .map_err(|e| other(format!("{e:?}")))?;
                    let role = Role::Authority(authority);
                    let peers = role_peers(&role, &me);
                    peer_hints = sanitize_peer_hints(saved_hints, &peers);
                    conflict_epoch = saved_conflict;
                    role
                }
                Saved::Member {
                    registry,
                    hints: legacy_hints,
                    peer_hints: saved_hints,
                    conflict_epoch: saved_conflict,
                } => {
                    let registry = registry.restore().map_err(|e| other(format!("{e:?}")))?;
                    let authority = registry.authority().to_owned();
                    let role = Role::Member(registry);
                    let peers = role_peers(&role, &me);
                    peer_hints = sanitize_peer_hints(saved_hints, &peers);
                    if !peer_hints.contains_key(&authority) && peers.iter().any(|p| p == &authority)
                    {
                        let clean = sanitize_hints(legacy_hints);
                        if !clean.is_empty() {
                            peer_hints.insert(authority, clean);
                        }
                    }
                    conflict_epoch = saved_conflict;
                    role
                }
                Saved::Removed { registry } => {
                    Role::Removed(registry.restore().map_err(|e| other(format!("{e:?}")))?)
                }
            },
        };
        Ok(Arc::new(Self {
            me,
            key: key.to_bytes(),
            relays,
            role: Mutex::new(role),
            changed: Condvar::new(),
            persist,
            link: OnceLock::new(),
            peer_hints: Mutex::new(peer_hints),
            routes_dirty: AtomicBool::new(false),
            conflict_epoch: Mutex::new(conflict_epoch),
            on_conflict: OnceLock::new(),
            pending: Mutex::new(Vec::new()),
            refusal: Mutex::new(None),
            held: Default::default(),
            door: Mutex::new(()),
            fleet: Mutex::new(Default::default()),
            sample: OnceLock::new(),
            backoff: Mutex::new(Default::default()),
        }))
    }

    fn lock(&self) -> MutexGuard<'_, Role> {
        self.role.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_on_conflict(&self, hook: ConflictHook) {
        let _ = self.on_conflict.set(hook);
    }

    pub fn conflict_epoch(&self) -> Option<u64> {
        *self
            .conflict_epoch
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    fn record_conflict(&self, role: &Role, epoch: u64) {
        {
            let mut slot = self
                .conflict_epoch
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if *slot == Some(epoch) {
                return;
            }
            *slot = Some(epoch);
        }
        let _ = self.save(role);
        if let Some(hook) = self.on_conflict.get() {
            hook(epoch);
        }
    }

    fn ensure_no_conflict(&self) -> io::Result<()> {
        if let Some(epoch) = self.conflict_epoch() {
            return Err(other(format!(
                "membership conflict at epoch {epoch}: new grants and invitations are blocked"
            )));
        }
        Ok(())
    }

    fn save(&self, role: &Role) -> io::Result<()> {
        let peer_hints = self
            .peer_hints
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let conflict_epoch = self.conflict_epoch();
        let saved = match role {
            Role::Authority(a) => Saved::Authority {
                state: a.state(),
                peer_hints,
                conflict_epoch,
            },
            Role::Member(r) => Saved::Member {
                registry: r.clone(),
                hints: peer_hints.get(r.authority()).cloned().unwrap_or_default(),
                peer_hints,
                conflict_epoch,
            },
            Role::Removed(r) => Saved::Removed {
                registry: r.clone(),
            },
            Role::None | Role::Joining(_) => return Ok(()),
        };
        (self.persist)(&serde_json::to_string(&saved).map_err(other)?)?;
        // Every state write includes all current routes.
        self.routes_dirty.store(false, Ordering::Relaxed);
        Ok(())
    }

    /// Machines that belong to the network now, this one apart. The link admits exactly these
    /// (plus whoever holds a grant or is listed in the configuration).
    pub fn peers(&self) -> Vec<String> {
        role_peers(&self.lock(), &self.me)
    }

    /// Connect to the running link: admit every current member and restore remembered routes.
    pub fn attach(&self, net: Arc<Net>, listen: Vec<String>) {
        let (peers, invited, saved) = {
            let role = self.lock();
            let peers = role_peers(&role, &self.me);
            // An invitation outlives a restart, so the machine it is for must still get in.
            let invited: Vec<String> = match &*role {
                Role::Authority(a) => {
                    let t = now();
                    let invites = a.state().invites.into_iter();
                    invites
                        .filter(|(_, member, until)| !member.is_empty() && *until > t)
                        .map(|(_, member, _)| member)
                        .collect()
                }
                _ => vec![],
            };
            let saved = self
                .peer_hints
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            (peers, invited, saved)
        };
        for peer in peers.iter().chain(&invited) {
            let _ = net.allow(peer);
        }
        // After a restart, peers' relays and addresses are not in the link yet: put them back.
        for peer in &peers {
            if let Some(hints) = saved.get(peer)
                && !hints.is_empty()
            {
                let _ = net.hint(peer, hints.clone());
            }
        }
        let _ = self.link.set((net, listen));
    }

    pub fn status(&self) -> Status {
        let conflict_epoch = self.conflict_epoch();
        match &*self.lock() {
            Role::None => Status {
                role: "none",
                network_id: None,
                epoch: 0,
                authority: None,
                members: vec![],
                conflict_epoch,
            },
            Role::Joining(i) => Status {
                role: "joining",
                network_id: Some(i.network_id.clone()),
                epoch: 0,
                authority: Some(i.authority.clone()),
                members: vec![],
                conflict_epoch,
            },
            Role::Authority(a) => {
                let s = a.state().current;
                Status {
                    role: "authority",
                    network_id: Some(s.network_id),
                    epoch: s.epoch,
                    authority: Some(s.authority),
                    members: s.members,
                    conflict_epoch,
                }
            }
            Role::Removed(r) => {
                let payload: serde_json::Value =
                    serde_json::from_str(&r.latest().payload).unwrap_or_default();
                Status {
                    role: "removed",
                    network_id: payload["network_id"].as_str().map(str::to_owned),
                    epoch: r.epoch(),
                    authority: payload["authority"].as_str().map(str::to_owned),
                    members: r.members().to_vec(),
                    conflict_epoch,
                }
            }
            Role::Member(r) => {
                let list: Vec<String> = r.members().to_vec();
                let payload: serde_json::Value =
                    serde_json::from_str(&r.latest().payload).unwrap_or_default();
                Status {
                    role: "member",
                    network_id: payload["network_id"].as_str().map(str::to_owned),
                    epoch: r.epoch(),
                    authority: payload["authority"].as_str().map(str::to_owned),
                    members: list,
                    conflict_epoch,
                }
            }
        }
    }

    pub fn create(&self, network_id: &str) -> io::Result<Status> {
        {
            let mut role = self.lock();
            if !matches!(*role, Role::None | Role::Removed(_)) {
                return Err(other("this machine is already in a network"));
            }
            let (authority, _first) =
                Authority::create(SecretKey::from_bytes(&self.key), network_id)
                    .map_err(|e| other(format!("{e:?}")))?;
            self.peer_hints
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            let next = Role::Authority(authority);
            self.save(&next)?;
            *role = next;
        }
        Ok(self.status())
    }

    /// An invitation for `member`, to hand over by another channel. Admits the key to connect.
    pub fn invite(&self, member: &str) -> io::Result<String> {
        self.ensure_no_conflict()?;
        let mut invitation = {
            let role = self.lock();
            let Role::Authority(authority) = &*role else {
                return Err(other(
                    "only the machine that created the network can invite",
                ));
            };
            let invitation = authority
                .invite(member, now())
                .map_err(|e| other(format!("{e:?}")))?;
            self.save(&role)?;
            invitation
        };
        invitation.relays = self.relays.clone();
        invitation.addresses = self.link.get().map(|(_, a)| a.clone()).unwrap_or_default();
        if let Some((net, _)) = self.link.get() {
            let _ = net.allow(member);
        }
        Ok(invitation.encode())
    }

    /// Use an invitation: ask the authority to add this machine and wait for its answer.
    pub fn join(&self, encoded: &str, wait: Duration) -> io::Result<Status> {
        let invitation = Invitation::decode(encoded).ok_or_else(|| other("not an invitation"))?;
        if !invitation.is_open() && invitation.member != self.me {
            return Err(other("this invitation is for another machine"));
        }
        let (net, _) = self
            .link
            .get()
            .ok_or_else(|| other("the network link is off"))?;
        {
            let mut role = self.lock();
            if !matches!(*role, Role::None | Role::Removed(_)) {
                return Err(other("this machine is already in a network"));
            }
            *role = Role::Joining(invitation.clone());
        }
        *self.refusal.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.held.store(false, Ordering::SeqCst);
        let _ = net.allow(&invitation.authority);
        // Its relays too, not only its addresses: behind a NAT the relay is the way in.
        let hints = usable_hints(invitation.relays.clone(), invitation.addresses.clone());
        if !hints.is_empty() {
            let _ = net.hint(&invitation.authority, hints);
        }
        // The send below must find the authority admitted and its address known.
        net.settle(Duration::from_secs(5));
        let request = || {
            frame(
                &invitation.authority,
                &PeerMessage::Join {
                    token: invitation.token.clone(),
                    member: self.me.clone(),
                },
            )
        };
        if net
            .send_timeout(request()?, Duration::from_secs(5))
            .is_err()
        {
            *self.lock() = Role::None;
            return Err(other("could not send the join request"));
        }
        let deadline = std::time::Instant::now() + wait;
        let mut role = self.lock();
        while matches!(*role, Role::Joining(_)) {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                *role = Role::None;
                return Err(other("the authority did not answer in time"));
            }
            let (next, waited) = self
                .changed
                .wait_timeout(role, left.min(ASK_AGAIN))
                .unwrap_or_else(|e| e.into_inner());
            role = next;
            // The request is lost if the authority could not be reached yet. The one before must
            // have left, or they would pile up behind a slow dial.
            if waited.timed_out()
                && !self.held.load(Ordering::SeqCst)
                && net.drain(Duration::ZERO)
                && let Ok(frame) = request()
            {
                let _ = net.send(frame);
            }
        }
        drop(role);
        if matches!(*self.lock(), Role::None) {
            let why = self
                .refusal
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            return Err(other(match why {
                Some(why) => format!("the authority refused the join: {why}"),
                None => "the authority refused the join".to_string(),
            }));
        }
        Ok(self.status())
    }

    /// Remove a machine for good, close its connection and tell the others.
    pub fn remove(&self, member: &str) -> io::Result<Status> {
        let signed = {
            let role = self.lock();
            let Role::Authority(authority) = &*role else {
                return Err(other(
                    "only the machine that created the network can remove members",
                ));
            };
            let signed = authority
                .revoke(member)
                .map_err(|e| other(format!("{e:?}")))?;
            self.peer_hints
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(member);
            self.save(&role)?;
            signed
        };
        if let Some((net, _)) = self.link.get() {
            // The removed machine hears of it before its connection closes, so it knows why.
            if let Ok(f) = frame(member, &membership_message(&signed)) {
                let _ = net.send(f);
                net.drain(Duration::from_secs(6));
            }
            let _ = net.revoke(member);
        }
        self.broadcast(&signed, Some(member));
        Ok(self.status())
    }

    fn broadcast(&self, signed: &Signed, skip: Option<&str>) {
        let Some((net, _)) = self.link.get() else {
            return;
        };
        for peer in self.peers() {
            if Some(peer.as_str()) == skip {
                continue;
            }
            if let Ok(f) = frame(&peer, &membership_message(signed)) {
                let _ = net.send(f);
            }
        }
    }

    /// Send our newest list to every member, so a machine that missed an update catches up.
    /// A member that does not answer is left alone for longer each time (30 s up to 10 minutes),
    /// and the sends are one at a time, so an unreachable machine costs at most one dial timeout.
    pub fn announce(&self) {
        if self.link.get().is_none() {
            return;
        }
        let Some(list) = (match &*self.lock() {
            Role::Authority(a) => Some(a.current()),
            Role::Member(r) => Some(r.latest().clone()),
            Role::None | Role::Joining(_) | Role::Removed(_) => None,
        }) else {
            return;
        };
        self.deliver(|peer| {
            // Our route goes first, so a peer that has to dial us back already knows how.
            [self.route_message(), membership_message(&list)]
                .iter()
                .filter_map(|m| frame(peer, m).ok())
                .collect()
        });
    }

    /// Send `build(peer)` to every member, one at a time. A member that does not take it is left
    /// alone for longer each time, so an unreachable machine costs at most one dial timeout a round.
    fn deliver(&self, build: impl Fn(&str) -> Vec<Frame>) {
        let Some((net, _)) = self.link.get() else {
            return;
        };
        for peer in self.peers() {
            let now = std::time::Instant::now();
            if let Some((until, _)) = self
                .backoff
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&peer)
                && *until > now
            {
                continue;
            }
            let errors = net.stats().link_errors;
            let frames = build(&peer);
            let sent = !frames.is_empty()
                && frames.into_iter().all(|f| net.send(f).is_ok())
                && net.drain(Duration::from_secs(8));
            let failed = !sent || net.stats().link_errors > errors;
            let mut backoff = self.backoff.lock().unwrap_or_else(|e| e.into_inner());
            if failed {
                let failures = backoff.get(&peer).map_or(0, |(_, n)| *n);
                backoff.insert(peer, (now + backoff_for(failures), failures + 1));
            } else {
                backoff.remove(&peer);
            }
        }
    }

    /// Where the load figures that go out in a heartbeat come from. Set once by the daemon.
    pub fn set_sample(&self, sample: Sample) {
        let _ = self.sample.set(sample);
    }

    /// Tell every member that we are alive and how loaded we are.
    pub fn heartbeat(&self) {
        let Some(sample) = self.sample.get() else {
            return;
        };
        let m = sample();
        // The pairing door closes by itself when no open invitation is left to use.
        self.close_door_if_idle();
        self.deliver(|peer| {
            frame(
                peer,
                &PeerMessage::Signal {
                    sessions: m.sessions,
                    mem_total_mib: m.mem_total_mib,
                    mem_available_mib: m.mem_available_mib,
                },
            )
            .into_iter()
            .collect()
        });
    }

    /// A member's heartbeat. Only members are believed, and the figures are kept as they come:
    /// they are a report, not an instruction.
    fn handle_signal(&self, peer: &str, metrics: Metrics) {
        if !self.peers().iter().any(|p| p == peer) {
            return;
        }
        self.fleet
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(peer.to_owned(), (std::time::Instant::now(), metrics));
        // The member just spoke to us, so do not keep it in backoff from an earlier outage.
        self.backoff
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(peer);
    }

    /// One row per other member, ordered by id, as of `now`. The row of a machine that went quiet
    /// keeps its last sample and says how old it is; there is exactly one row per machine however
    /// often it comes and goes.
    pub fn fleet_at(&self, now: std::time::Instant) -> Vec<FleetRow> {
        let seen = self.fleet.lock().unwrap_or_else(|e| e.into_inner());
        let mut rows: Vec<FleetRow> = self
            .peers()
            .into_iter()
            .map(|id| match seen.get(&id) {
                None => FleetRow {
                    id,
                    presence: "unknown",
                    age: None,
                    metrics: None,
                },
                Some((at, metrics)) => {
                    let age = now.saturating_duration_since(*at);
                    let presence = if age < UNKNOWN_AFTER {
                        "online"
                    } else if age < OFFLINE_AFTER {
                        "unknown"
                    } else {
                        "offline"
                    };
                    FleetRow {
                        id,
                        presence,
                        age: Some(age),
                        metrics: Some(*metrics),
                    }
                }
            })
            .collect();
        rows.sort_by(|a, b| a.id.cmp(&b.id));
        rows
    }

    pub fn fleet(&self) -> Vec<FleetRow> {
        self.fleet_at(std::time::Instant::now())
    }

    /// How a member is reached right now. Asked of the link, with a short wait.
    pub fn path(&self, peer: &str) -> Option<crate::net::PathInfo> {
        self.link.get()?.0.path(peer, Duration::from_millis(500))
    }

    /// This machine's route: the relays it is configured with and the addresses it listens on.
    /// Sent with every announcement, so a member that changes relay is found at the new one.
    fn route_message(&self) -> PeerMessage {
        PeerMessage::Route {
            relays: self.relays.clone(),
            addresses: self.link.get().map(|(_, a)| a.clone()).unwrap_or_default(),
        }
    }

    /// A member says where it can be reached. Only members are believed, the lists are bounded and
    /// only well-formed entries are kept: a relay must be an `https://` URL, an address a socket address.
    /// Remembered on disk when it changes, so a restart with another relay list still reaches peers.
    fn handle_route(&self, peer: &str, relays: Vec<String>, addresses: Vec<String>) {
        let hints = usable_hints(relays, addresses);
        if hints.is_empty() {
            return;
        }
        {
            let role = self.lock();
            if !role_peers(&role, &self.me).iter().any(|p| p == peer) {
                return;
            }
            {
                let mut map = self.peer_hints.lock().unwrap_or_else(|e| e.into_inner());
                if map.get(peer) != Some(&hints) {
                    map.insert(peer.to_owned(), hints.clone());
                    self.routes_dirty.store(true, Ordering::Relaxed);
                }
            }
            if self.routes_dirty.load(Ordering::Relaxed) {
                let _ = self.save(&role);
            }
        }
        self.backoff
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(peer);
        if let Some((net, _)) = self.link.get() {
            let _ = net.hint(peer, hints);
        }
    }

    /// Our newest list for a peer that has just said hello.
    pub fn greeting(&self, peer: &str) -> Option<Frame> {
        let latest = match &*self.lock() {
            Role::Authority(a) => a.current(),
            Role::Member(r) => r.latest().clone(),
            Role::None | Role::Joining(_) | Role::Removed(_) => return None,
        };
        frame(peer, &membership_message(&latest)).ok()
    }

    /// Handle a membership message from `peer`. Returns what to send back.
    pub fn handle(&self, peer: &str, message: PeerMessage) -> Vec<Frame> {
        match message {
            PeerMessage::Join { token, member } => self.handle_join(peer, &token, &member),
            PeerMessage::Joined { payload, signature } => {
                self.handle_joined(peer, Signed { payload, signature })
            }
            PeerMessage::Membership { payload, signature } => {
                self.handle_list(peer, Signed { payload, signature })
            }
            PeerMessage::Rejected {
                rejection: Rejection::Join { detail },
            } => {
                self.handle_refusal(peer, detail);
                vec![]
            }
            PeerMessage::Pending { .. } => {
                if matches!(&*self.lock(), Role::Joining(i) if i.authority == peer) {
                    self.held.store(true, Ordering::SeqCst);
                }
                vec![]
            }
            PeerMessage::Route { relays, addresses } => {
                self.handle_route(peer, relays, addresses);
                vec![]
            }
            PeerMessage::Signal {
                sessions,
                mem_total_mib,
                mem_available_mib,
            } => {
                self.handle_signal(
                    peer,
                    Metrics {
                        sessions,
                        mem_total_mib,
                        mem_available_mib,
                    },
                );
                vec![]
            }
            _ => vec![],
        }
    }

    fn handle_join(&self, peer: &str, token: &str, member: &str) -> Vec<Frame> {
        let refuse = |detail: &str| {
            frame(
                peer,
                &PeerMessage::Rejected {
                    rejection: Rejection::Join {
                        detail: detail.into(),
                    },
                },
            )
            .into_iter()
            .collect::<Vec<_>>()
        };
        // A machine joins as itself: the key on the connection is the key it asks to add.
        if member != peer {
            return refuse("the member is not the machine on this connection");
        }
        // Already in: our answer was lost and it asked again. It gets the same one, not a refusal.
        if let Role::Authority(authority) = &*self.lock()
            && peer != self.me
            && authority.state().current.members.iter().any(|m| m == peer)
        {
            let Signed { payload, signature } = authority.current();
            return frame(peer, &PeerMessage::Joined { payload, signature })
                .into_iter()
                .collect();
        }
        // An open invitation does not add anyone by itself: the request waits for a person.
        {
            let role = self.lock();
            if let Role::Authority(authority) = &*role {
                match authority.request(token, member, now()) {
                    Ok(()) => return self.hold_request(authority, peer, token, member),
                    // Not an open invitation (or not a valid id): the ordinary path decides.
                    Err(JoinError::InvalidMember) => {}
                    Err(e) => {
                        drop(role);
                        return refuse(&format!("{e:?}"));
                    }
                }
            }
        }
        let signed = {
            let role = self.lock();
            let Role::Authority(authority) = &*role else {
                return refuse("this machine is not the authority of a network");
            };
            match authority.join(token, member, now()) {
                Ok(signed) => {
                    if self.save(&role).is_err() {
                        return refuse("the authority could not save its state");
                    }
                    signed
                }
                Err(e) => {
                    // An invitation that ran out also stops admitting the machine it was for.
                    if matches!(e, poimen_net::membership::JoinError::Expired)
                        && let Some((net, _)) = self.link.get()
                    {
                        let _ = net.revoke(member);
                    }
                    return refuse(&format!("{e:?}"));
                }
            }
        };
        let mut out: Vec<Frame> = frame(
            peer,
            &PeerMessage::Joined {
                payload: signed.payload.clone(),
                signature: signed.signature.clone(),
            },
        )
        .into_iter()
        .collect();
        if let Some((net, _)) = self.link.get() {
            let _ = net.allow(member);
        }
        // The other members learn of the new one now.
        for member in self.peers() {
            if member != peer
                && let Ok(f) = frame(&member, &membership_message(&signed))
            {
                out.push(f);
            }
        }
        out
    }

    /// The authority said no to a join. Only the authority this machine is joining may say so.
    fn handle_refusal(&self, peer: &str, detail: String) {
        let mut role = self.lock();
        let Role::Joining(invitation) = &*role else {
            return;
        };
        if peer != invitation.authority {
            return;
        }
        *self.refusal.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(detail.chars().take(120).collect());
        *role = Role::None;
        // The authority may be closing this connection: a new request must not travel on it. Queued
        // before the role is released, so it cannot undo the `allow` of the next join.
        if let Some((net, _)) = self.link.get() {
            let _ = net.revoke(peer);
        }
        drop(role);
        self.changed.notify_all();
    }

    /// Keep a request to join until a person approves or denies it, and tell the machine so, with
    /// the code that person should compare. One request per machine; the newest replaces its own.
    fn hold_request(
        &self,
        authority: &Authority,
        peer: &str,
        token: &str,
        member: &str,
    ) -> Vec<Frame> {
        let me = self.me.clone();
        let code = pairing_code(token, &me, member);
        {
            let mut pending = self.live_pending(authority);
            pending.retain(|p| p.member != member);
            if pending.len() >= MAX_PENDING {
                drop(pending);
                return frame(
                    peer,
                    &PeerMessage::Rejected {
                        rejection: Rejection::Join {
                            detail: "too many requests are waiting".into(),
                        },
                    },
                )
                .into_iter()
                .collect();
            }
            pending.push(PendingJoin {
                member: member.to_owned(),
                code: code.clone(),
                token: token.to_owned(),
                at: std::time::Instant::now(),
            });
        }
        frame(peer, &PeerMessage::Pending { code })
            .into_iter()
            .collect()
    }

    /// An open invitation: for whoever holds it, once a person approves. Opens the door to
    /// machines that are not listed, only so they can ask. Authority only.
    pub fn pair(&self) -> io::Result<String> {
        self.ensure_no_conflict()?;
        let _door = self.door.lock().unwrap_or_else(|e| e.into_inner());
        let mut invitation = {
            let role = self.lock();
            let Role::Authority(authority) = &*role else {
                return Err(other(
                    "only the machine that created the network can pair new machines",
                ));
            };
            let invitation = authority.invite_open(now());
            self.save(&role)?;
            invitation
        };
        invitation.relays = self.relays.clone();
        invitation.addresses = self.link.get().map(|(_, a)| a.clone()).unwrap_or_default();
        if let Some((net, _)) = self.link.get() {
            let _ = net.guests(true);
            // Whoever gets the invitation may use it at once.
            net.settle(Duration::from_secs(5));
        }
        Ok(invitation.encode())
    }

    // A request may arrive seconds before the invitation expires. Check the authority's
    // deadline, not the age of the row. Always take the role lock before the queue lock.
    fn live_pending(&self, authority: &Authority) -> MutexGuard<'_, Vec<PendingJoin>> {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let t = now();
        pending.retain(|p| authority.request(&p.token, &p.member, t).is_ok());
        pending
    }

    /// Requests still eligible for a decision, oldest first.
    pub fn pending(&self) -> Vec<PendingJoin> {
        match &*self.lock() {
            Role::Authority(authority) => self.live_pending(authority).clone(),
            _ => Vec::new(),
        }
    }

    fn pick(pending: &[PendingJoin], who: &str) -> io::Result<PendingJoin> {
        let who = who.trim().to_ascii_lowercase();
        let found: Vec<&PendingJoin> = pending
            .iter()
            .filter(|p| match who.split_once('@') {
                Some((id, code)) => p.member == id && p.code == code,
                None => p.code == who || (who.len() >= 6 && p.member.starts_with(&who)),
            })
            .collect();
        match found.as_slice() {
            [one] => Ok((*one).clone()),
            [] => Err(other("no waiting request matches that code or id")),
            _ => Err(other(
                "that matches more than one waiting request: use more of the id",
            )),
        }
    }

    /// Add the machine whose request a person has checked. Spends the invitation.
    pub fn approve(&self, who: &str) -> io::Result<Status> {
        self.ensure_no_conflict()?;
        let _door = self.door.lock().unwrap_or_else(|e| e.into_inner());
        // Keep the role locked from selection through consumption. A retry with a new
        // invitation must not replace the reviewed request between these operations.
        let (request, signed, others) = {
            let role = self.lock();
            let Role::Authority(authority) = &*role else {
                return Err(other("only the authority approves"));
            };
            let mut pending = self.live_pending(authority);
            let request = Self::pick(&pending, who)?;
            let signed = authority
                .join(&request.token, &request.member, now())
                .map_err(|e| other(format!("{e:?}")))?;
            self.save(&role)?;
            // The invitation is spent, so every other request made with it is void.
            let voided: Vec<String> = pending
                .iter()
                .filter(|p| p.token == request.token && p.member != request.member)
                .map(|p| p.member.clone())
                .collect();
            pending.retain(|p| p.token != request.token);
            (request, signed, voided)
        };
        if let Some((net, _)) = self.link.get() {
            for member in &others {
                if let Ok(f) = frame(
                    member,
                    &PeerMessage::Rejected {
                        rejection: Rejection::Join {
                            detail: "the invitation was used by another machine".into(),
                        },
                    },
                ) {
                    let _ = net.send(f);
                }
            }
        }
        if let Some((net, _)) = self.link.get() {
            let _ = net.allow(&request.member);
            if let Ok(f) = frame(
                &request.member,
                &PeerMessage::Joined {
                    payload: signed.payload.clone(),
                    signature: signed.signature.clone(),
                },
            ) {
                let _ = net.send(f);
            }
        }
        self.broadcast(&signed, Some(&request.member));
        // Let the answers leave before the door closes on the machines that were turned away.
        if let Some((net, _)) = self.link.get() {
            net.drain(Duration::from_secs(3));
        }
        self.shut_door_if_idle();
        if let Some((net, _)) = self.link.get() {
            net.settle(Duration::from_secs(3));
        }
        Ok(self.status())
    }

    /// Turn a request down. The invitation stays valid for the machine that should have it.
    pub fn deny(&self, who: &str) -> io::Result<Status> {
        let _door = self.door.lock().unwrap_or_else(|e| e.into_inner());
        let request = {
            let role = self.lock();
            let Role::Authority(authority) = &*role else {
                return Err(other("only the authority denies requests"));
            };
            let mut pending = self.live_pending(authority);
            let request = Self::pick(&pending, who)?;
            pending.retain(|p| p.member != request.member);
            request
        };
        if let Some((net, _)) = self.link.get()
            && let Ok(f) = frame(
                &request.member,
                &PeerMessage::Rejected {
                    rejection: Rejection::Join {
                        detail: "denied by the authority".into(),
                    },
                },
            )
        {
            let _ = net.send(f);
            net.drain(Duration::from_secs(3));
        }
        Ok(self.status())
    }

    /// Close the pairing door once no open invitation is left to use. Called with every heartbeat.
    pub fn close_door_if_idle(&self) {
        // Busy: the next heartbeat does it.
        if let Ok(_door) = self.door.try_lock() {
            self.shut_door_if_idle();
        }
    }

    fn shut_door_if_idle(&self) {
        let open = match &*self.lock() {
            Role::Authority(a) => {
                let t = now();
                a.state()
                    .invites
                    .iter()
                    .any(|(_, member, until)| member.is_empty() && *until > t)
            }
            _ => false,
        };
        if !open && let Some((net, _)) = self.link.get() {
            let _ = net.guests(false);
        }
    }

    fn handle_joined(&self, peer: &str, signed: Signed) -> Vec<Frame> {
        let mut role = self.lock();
        let Role::Joining(invitation) = &*role else {
            return vec![];
        };
        if peer != invitation.authority {
            return vec![];
        }
        let mut joined = false;
        match Registry::join(&signed, &invitation.authority, &invitation.network_id) {
            Ok(registry) if registry.is_member(&self.me) => {
                let auth_hints =
                    usable_hints(invitation.relays.clone(), invitation.addresses.clone());
                {
                    let mut map = self.peer_hints.lock().unwrap_or_else(|e| e.into_inner());
                    map.clear();
                    if !auth_hints.is_empty() {
                        map.insert(invitation.authority.clone(), auth_hints);
                    }
                }
                let next = Role::Member(registry);
                if self.save(&next).is_ok() {
                    *role = next;
                    joined = true;
                } else {
                    self.peer_hints
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clear();
                    *role = Role::None;
                }
            }
            _ => *role = Role::None,
        }
        drop(role);
        if let Some((net, _)) = self.link.get() {
            for p in self.peers() {
                let _ = net.allow(&p);
            }
        }
        self.changed.notify_all();
        if joined {
            frame(peer, &self.route_message()).into_iter().collect()
        } else {
            vec![]
        }
    }

    fn handle_list(&self, peer: &str, signed: Signed) -> Vec<Frame> {
        let mut role = self.lock();
        let before: Vec<String>;
        let outcome = match &mut *role {
            Role::Member(registry) => {
                before = registry.members().to_vec();
                match registry.accept(&signed) {
                    Ok(o) => Some((o, registry.members().to_vec(), registry.latest().clone())),
                    Err(Reject::Conflict { epoch }) => {
                        let ours = registry.latest().clone();
                        self.record_conflict(&role, epoch);
                        drop(role);
                        return frame(peer, &membership_message(&ours))
                            .into_iter()
                            .collect();
                    }
                    Err(_) => {
                        // We hold something the sender does not, or it sent junk: tell it ours if newer.
                        let ours = registry.latest().clone();
                        drop(role);
                        return frame(peer, &membership_message(&ours))
                            .into_iter()
                            .collect();
                    }
                }
            }
            // The authority is the source of truth: it never takes a list from a peer. A peer that
            // holds an older one gets the current list back. If a conflicting authority-signed list
            // appears for the same epoch, record the conflict so new grants are blocked.
            Role::Authority(authority) => {
                let ours = authority.current();
                let network_id = authority.state().current.network_id;
                if ours.payload != signed.payload
                    && let Ok(mut probe) = Registry::join(&ours, &self.me, &network_id)
                    && let Err(Reject::Conflict { epoch }) = probe.accept(&signed)
                {
                    self.record_conflict(&role, epoch);
                }
                drop(role);
                return if ours.payload == signed.payload {
                    vec![]
                } else {
                    frame(peer, &membership_message(&ours))
                        .into_iter()
                        .collect()
                };
            }
            Role::None | Role::Joining(_) | Role::Removed(_) => return vec![],
        };
        let Some((poimen_net::membership::Outcome::Updated, members, latest)) = outcome else {
            return vec![];
        };
        // A list that no longer names this machine is the news that it was removed.
        let removed = !members.contains(&self.me);
        if removed && let Role::Member(registry) = std::mem::replace(&mut *role, Role::None) {
            *role = Role::Removed(registry);
        }
        {
            let mut map = self.peer_hints.lock().unwrap_or_else(|e| e.into_inner());
            if removed {
                map.clear();
            } else {
                map.retain(|id, _| members.contains(id) && *id != self.me);
            }
        }
        let saved = self.save(&role);
        drop(role);
        if saved.is_err() {
            return vec![];
        }
        // Whoever left the list loses their connection and their place; whoever joined is admitted.
        // A machine that was removed closes every network connection and admits none.
        if removed {
            if let Some((net, _)) = self.link.get() {
                for gone in before.iter().filter(|m| **m != self.me) {
                    let _ = net.revoke(gone);
                }
            }
            return vec![];
        }
        if let Some((net, _)) = self.link.get() {
            for gone in before
                .iter()
                .filter(|m| !members.contains(m) && **m != self.me)
            {
                let _ = net.revoke(gone);
            }
            for new in members
                .iter()
                .filter(|m| !before.contains(m) && **m != self.me)
            {
                let _ = net.allow(new);
            }
        }
        // Pass it on, so a list reaches machines the authority cannot reach right now.
        let mut out = vec![];
        for member in self.peers().into_iter().filter(|p| p != peer) {
            if let Ok(f) = frame(&member, &membership_message(&latest)) {
                out.push(f);
            }
        }
        out
    }
}

fn membership_message(signed: &Signed) -> PeerMessage {
    PeerMessage::Membership {
        payload: signed.payload.clone(),
        signature: signed.signature.clone(),
    }
}

fn frame(peer: &str, message: &PeerMessage) -> io::Result<Frame> {
    Ok(Frame {
        peer: peer.to_owned(),
        payload: serde_json::to_vec(message).map_err(other)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::membership::pairing_code;

    fn id(key: &SecretKey) -> String {
        key.public().to_string()
    }

    fn open(key: &SecretKey, saved: Option<&str>) -> (Arc<Network>, Arc<Mutex<Vec<String>>>) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let sink = log.clone();
        let persist: Persist = Box::new(move |state| {
            sink.lock().unwrap().push(state.to_owned());
            Ok(())
        });
        let key = SecretKey::from_bytes(&key.to_bytes());
        (Network::open(key, saved, vec![], persist).unwrap(), log)
    }

    fn decode(frames: &[Frame]) -> Vec<PeerMessage> {
        frames
            .iter()
            .map(|f| serde_json::from_slice(&f.payload).unwrap())
            .collect()
    }

    /// An authority with one invitation made for `member`, and the encoded text of it.
    fn authority_inviting(
        member: &SecretKey,
    ) -> (Arc<Network>, SecretKey, String, Arc<Mutex<Vec<String>>>) {
        let key = SecretKey::generate();
        let (net, log) = open(&key, None);
        net.create("net-1").unwrap();
        let text = net.invite(&id(member)).unwrap();
        (net, key, text, log)
    }

    #[test]
    fn a_join_must_come_from_the_machine_it_names_and_does_not_burn_the_invitation() {
        let (bob, mallory) = (SecretKey::generate(), SecretKey::generate());
        let (net, _, text, _) = authority_inviting(&bob);
        let token = Invitation::decode(&text).unwrap().token;
        // Mallory's connection asks to add Bob: refused, nothing changes.
        let out = net.handle(
            &id(&mallory),
            PeerMessage::Join {
                token: token.clone(),
                member: id(&bob),
            },
        );
        assert!(matches!(
            decode(&out).as_slice(),
            [PeerMessage::Rejected {
                rejection: Rejection::Join { .. }
            }]
        ));
        // Mallory cannot use Bob's token for herself either.
        let out = net.handle(
            &id(&mallory),
            PeerMessage::Join {
                token: token.clone(),
                member: id(&mallory),
            },
        );
        assert!(matches!(
            decode(&out).as_slice(),
            [PeerMessage::Rejected { .. }]
        ));
        assert_eq!(net.status().members.len(), 1);
        // Bob, from his own connection, still can.
        let out = net.handle(
            &id(&bob),
            PeerMessage::Join {
                token,
                member: id(&bob),
            },
        );
        assert!(matches!(
            decode(&out).first(),
            Some(PeerMessage::Joined { .. })
        ));
        assert_eq!(net.status().members.len(), 2);
        // The answer was lost and he asks again: the same answer, and nothing else changes.
        let epoch = net.status().epoch;
        let again = net.handle(
            &id(&bob),
            PeerMessage::Join {
                token: Invitation::decode(&text).unwrap().token,
                member: id(&bob),
            },
        );
        assert_eq!(again.len(), 1);
        assert_eq!(again[0].payload, out[0].payload);
        assert_eq!(net.status().epoch, epoch);
        // Once removed, the spent invitation is worth nothing.
        net.remove(&id(&bob)).unwrap();
        let out = net.handle(
            &id(&bob),
            PeerMessage::Join {
                token: Invitation::decode(&text).unwrap().token,
                member: id(&bob),
            },
        );
        assert!(matches!(
            decode(&out).as_slice(),
            [PeerMessage::Rejected { .. }]
        ));
    }

    #[test]
    fn only_the_authority_can_answer_a_join_and_only_while_joining() {
        let bob = SecretKey::generate();
        let (authority, auth_key, text, _) = authority_inviting(&bob);
        let invitation = Invitation::decode(&text).unwrap();
        let (b, _) = open(&bob, None);
        // Not in a network: an unsolicited "joined" does nothing.
        let Some(PeerMessage::Joined { payload, signature }) = decode(&authority.handle(
            &id(&bob),
            PeerMessage::Join {
                token: invitation.token.clone(),
                member: id(&bob),
            },
        ))
        .into_iter()
        .next() else {
            panic!("expected joined")
        };
        b.handle(
            &id(&auth_key),
            PeerMessage::Joined {
                payload: payload.clone(),
                signature: signature.clone(),
            },
        );
        assert_eq!(b.status().role, "none");
        // Joining, but the answer arrives from someone who is not the authority.
        *b.lock() = Role::Joining(invitation.clone());
        b.handle(
            &id(&SecretKey::generate()),
            PeerMessage::Joined {
                payload: payload.clone(),
                signature: signature.clone(),
            },
        );
        assert_eq!(b.status().role, "joining");
        // The authority's answer works, and a list not signed by it would not.
        b.handle(&id(&auth_key), PeerMessage::Joined { payload, signature });
        assert_eq!(b.status().role, "member");
        assert_eq!(b.status().epoch, 2);
    }

    #[test]
    fn a_forged_or_old_list_changes_nothing_and_a_stale_peer_is_told_the_current_one() {
        let bob = SecretKey::generate();
        let (authority, auth_key, text, _) = authority_inviting(&bob);
        let invitation = Invitation::decode(&text).unwrap();
        let joined = authority.handle(
            &id(&bob),
            PeerMessage::Join {
                token: invitation.token.clone(),
                member: id(&bob),
            },
        );
        let Some(PeerMessage::Joined { payload, signature }) = decode(&joined).into_iter().next()
        else {
            panic!()
        };
        let (b, _) = open(&bob, None);
        *b.lock() = Role::Joining(invitation);
        b.handle(
            &id(&auth_key),
            PeerMessage::Joined {
                payload: payload.clone(),
                signature: signature.clone(),
            },
        );
        // A list signed by a stranger is ignored.
        let stranger = SecretKey::generate();
        let (other, _) = open(&stranger, None);
        other.create("net-1").unwrap();
        let Some(PeerMessage::Membership {
            payload: fp,
            signature: fs,
        }) = other
            .greeting(&id(&bob))
            .and_then(|f| serde_json::from_slice::<PeerMessage>(&f.payload).ok())
        else {
            panic!()
        };
        let answer = b.handle(
            &id(&stranger),
            PeerMessage::Membership {
                payload: fp,
                signature: fs,
            },
        );
        // The member answers a bad list with its own newest one; its state did not move.
        assert!(matches!(
            decode(&answer).as_slice(),
            [PeerMessage::Membership { .. }]
        ));
        assert_eq!(b.status().epoch, 2);
        // The authority never takes a list from a peer; a stale peer gets the current one back.
        let first = {
            let (a2, _) = open(&auth_key, None);
            a2.create("net-1").unwrap();
            let Some(PeerMessage::Membership { payload, signature }) =
                serde_json::from_slice::<PeerMessage>(&a2.greeting(&id(&bob)).unwrap().payload)
                    .ok()
            else {
                panic!()
            };
            PeerMessage::Membership { payload, signature }
        };
        let reply = authority.handle(&id(&bob), first);
        let Some(PeerMessage::Membership { payload: now, .. }) = decode(&reply).into_iter().next()
        else {
            panic!("the stale peer was not answered")
        };
        assert!(now.contains("\"epoch\":2"));
    }

    #[test]
    fn state_is_saved_on_every_change_and_checked_again_when_loaded() {
        let key = SecretKey::generate();
        let (net, log) = open(&key, None);
        net.create("net-1").unwrap();
        let bob = SecretKey::generate();
        let text = net.invite(&id(&bob)).unwrap();
        let token = Invitation::decode(&text).unwrap().token;
        net.handle(
            &id(&bob),
            PeerMessage::Join {
                token,
                member: id(&bob),
            },
        );
        net.remove(&id(&bob)).unwrap();
        let saved = log.lock().unwrap().clone();
        assert!(saved.len() >= 4, "saved {} times", saved.len());
        let last = saved.last().unwrap().clone();
        // Reopening gives the same network.
        let (again, _) = open(&key, Some(&last));
        assert_eq!(again.status(), net.status());
        assert_eq!(again.status().epoch, 3);
        // Another machine's key cannot load the authority's state.
        let wrong = Network::open(
            SecretKey::generate(),
            Some(&last),
            vec![],
            Box::new(|_| Ok(())),
        );
        assert!(wrong.is_err());
    }

    #[test]
    fn a_members_saved_list_is_verified_again_so_an_edited_file_is_refused() {
        let bob = SecretKey::generate();
        let (authority, auth_key, text, _) = authority_inviting(&bob);
        let invitation = Invitation::decode(&text).unwrap();
        let joined = authority.handle(
            &id(&bob),
            PeerMessage::Join {
                token: invitation.token.clone(),
                member: id(&bob),
            },
        );
        let Some(PeerMessage::Joined { payload, signature }) = decode(&joined).into_iter().next()
        else {
            panic!()
        };
        let (b, log) = open(&bob, None);
        *b.lock() = Role::Joining(invitation);
        b.handle(&id(&auth_key), PeerMessage::Joined { payload, signature });
        let saved = log
            .lock()
            .unwrap()
            .last()
            .cloned()
            .expect("the member state was saved");
        let (again, _) = open(&bob, Some(&saved));
        assert_eq!(again.status(), b.status());
        // An edited list in the file breaks its signature, so the daemon refuses to load it.
        let mut value: serde_json::Value = serde_json::from_str(&saved).unwrap();
        let payload = value["registry"]["latest"]["payload"]
            .as_str()
            .unwrap()
            .to_owned();
        for edited in [
            payload.replace("\"epoch\":2", "\"epoch\":7"),
            payload.replace("\"revoked\":[]", "\"revoked\":[\"00\"]"),
        ] {
            assert_ne!(edited, payload);
            value["registry"]["latest"]["payload"] = serde_json::Value::String(edited);
            let text = value.to_string();
            let reopened = Network::open(
                SecretKey::from_bytes(&bob.to_bytes()),
                Some(&text),
                vec![],
                Box::new(|_| Ok(())),
            );
            assert!(reopened.is_err());
        }
    }

    #[test]
    fn a_member_that_hears_it_was_removed_goes_quiet_keeps_the_news_and_can_start_again() {
        let bob = SecretKey::generate();
        let (authority, auth_key, text, _) = authority_inviting(&bob);
        let invitation = Invitation::decode(&text).unwrap();
        let joined = authority.handle(
            &id(&bob),
            PeerMessage::Join {
                token: invitation.token.clone(),
                member: id(&bob),
            },
        );
        let Some(PeerMessage::Joined { payload, signature }) = decode(&joined).into_iter().next()
        else {
            panic!()
        };
        let (b, log) = open(&bob, None);
        *b.lock() = Role::Joining(invitation);
        b.handle(&id(&auth_key), PeerMessage::Joined { payload, signature });
        assert_eq!(b.status().role, "member");
        assert_eq!(b.peers(), vec![id(&auth_key)]);

        authority.remove(&id(&bob)).unwrap();
        let Some(PeerMessage::Membership { payload, signature }) = authority
            .greeting(&id(&bob))
            .and_then(|f| serde_json::from_slice::<PeerMessage>(&f.payload).ok())
        else {
            panic!()
        };
        let out = b.handle(
            &id(&auth_key),
            PeerMessage::Membership { payload, signature },
        );
        assert!(out.is_empty(), "a removed machine passes nothing on");
        let status = b.status();
        assert_eq!((status.role, status.epoch), ("removed", 3));
        assert!(b.peers().is_empty());
        assert!(b.greeting(&id(&auth_key)).is_none());

        // The news survives a restart, and the machine can then make or join another network.
        let saved = log.lock().unwrap().last().cloned().unwrap();
        assert!(saved.contains("\"role\":\"removed\""));
        let (again, _) = open(&bob, Some(&saved));
        assert_eq!(again.status().role, "removed");
        assert_eq!(again.create("net-2").unwrap().role, "authority");
    }

    /// A link that records what the network asks of it, so routes and announcements are observable.
    type Sent = Arc<Mutex<Vec<(String, String)>>>;
    type Hints = Arc<Mutex<Vec<(String, Vec<String>)>>>;

    #[derive(Default)]
    struct Spy {
        sent: Sent,
        hints: Hints,
        fail: Arc<std::sync::atomic::AtomicBool>,
    }

    impl crate::net::Transport for Spy {
        async fn send(&self, frame: Frame) -> io::Result<()> {
            if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(io::Error::other("unreachable"));
            }
            let kind = match serde_json::from_slice::<PeerMessage>(&frame.payload) {
                Ok(PeerMessage::Route { .. }) => "route",
                Ok(PeerMessage::Membership { .. }) => "membership",
                Ok(PeerMessage::Signal { .. }) => "signal",
                _ => "other",
            };
            self.sent.lock().unwrap().push((frame.peer, kind.into()));
            Ok(())
        }
        async fn recv(&self) -> io::Result<Option<Frame>> {
            std::future::pending().await
        }
        async fn hint(&self, peer: &str, addresses: &[String]) {
            self.hints
                .lock()
                .unwrap()
                .push((peer.into(), addresses.to_vec()));
        }
    }

    /// An authority with one member, bob, and a spy link attached.
    fn authority_with_member_and_spy() -> (
        Arc<Network>,
        String,
        Sent,
        Hints,
        Arc<std::sync::atomic::AtomicBool>,
    ) {
        let bob = SecretKey::generate();
        let key = SecretKey::generate();
        let log = Arc::new(Mutex::new(Vec::new()));
        let sink = log.clone();
        let persist: Persist = Box::new(move |state| {
            sink.lock().unwrap().push(state.to_owned());
            Ok(())
        });
        let net = Network::open(
            SecretKey::from_bytes(&key.to_bytes()),
            None,
            vec!["https://relay.example.com".into()],
            persist,
        )
        .unwrap();
        net.create("net-1").unwrap();
        let text = net.invite(&id(&bob)).unwrap();
        let token = Invitation::decode(&text).unwrap().token;
        net.handle(
            &id(&bob),
            PeerMessage::Join {
                token,
                member: id(&bob),
            },
        );
        let spy = Spy::default();
        let (sent, hints, fail) = (spy.sent.clone(), spy.hints.clone(), spy.fail.clone());
        let (link, _inbox) = Net::start(spy, crate::net::Limits::default()).unwrap();
        net.attach(Arc::new(link), vec!["10.0.0.1:7000".into()]);
        (net, id(&bob), sent, hints, fail)
    }

    #[test]
    fn a_member_that_changes_relay_is_found_at_the_new_one() {
        let (net, bob, _, hints, _) = authority_with_member_and_spy();
        let link = net.link.get().unwrap().0.clone();
        // A member says where it is now: relays and addresses are taken, junk is not.
        net.handle(
            &bob,
            PeerMessage::Route {
                relays: vec![
                    "https://new-relay.example.com".into(),
                    "http://plain.example.com".into(),
                    "https://a b".into(),
                    "https://x1".into(),
                    "https://x2".into(),
                    "https://x3".into(),
                    "https://x4".into(),
                ],
                addresses: vec!["192.168.1.9:7000".into(), "not-an-address".into()],
            },
        );
        link.settle(Duration::from_secs(5));
        let seen = hints.lock().unwrap().clone();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, bob);
        // Four relays at most, all https and well formed, then the good address.
        assert_eq!(
            seen[0].1,
            vec![
                "https://new-relay.example.com",
                "https://x1",
                "https://x2",
                "https://x3",
                "192.168.1.9:7000"
            ]
        );
        // A machine that is not a member is not believed.
        let stranger = id(&SecretKey::generate());
        net.handle(
            &stranger,
            PeerMessage::Route {
                relays: vec!["https://evil.example.com".into()],
                addresses: vec![],
            },
        );
        link.settle(Duration::from_secs(5));
        assert_eq!(hints.lock().unwrap().len(), 1);
    }

    #[test]
    fn an_announcement_sends_the_route_before_the_list_and_leaves_a_silent_member_alone() {
        let (net, bob, sent, _, fail) = authority_with_member_and_spy();
        net.announce();
        assert_eq!(
            sent.lock().unwrap().clone(),
            vec![
                (bob.clone(), "route".to_string()),
                (bob.clone(), "membership".to_string())
            ]
        );
        // The member stops answering: the next round tries once, then leaves it alone for a while.
        fail.store(true, std::sync::atomic::Ordering::SeqCst);
        net.announce();
        fail.store(false, std::sync::atomic::Ordering::SeqCst);
        let after_failure = sent.lock().unwrap().len();
        net.announce();
        assert_eq!(
            sent.lock().unwrap().len(),
            after_failure,
            "a silent member was announced to again at once"
        );
    }

    fn signal(sessions: u32) -> PeerMessage {
        PeerMessage::Signal {
            sessions,
            mem_total_mib: 16_000,
            mem_available_mib: 9_000,
        }
    }

    #[test]
    fn a_quiet_member_goes_unknown_then_offline_and_keeps_its_last_sample_with_its_age() {
        let (net, bob, _, _, _) = authority_with_member_and_spy();
        // Never heard from: unknown, with nothing to show.
        let row = net.fleet().remove(0);
        assert_eq!(
            (row.id.as_str(), row.presence, row.age, row.metrics),
            (bob.as_str(), "unknown", None, None)
        );

        net.handle(&bob, signal(3));
        let t0 = std::time::Instant::now();
        let at = |secs: u64| net.fleet_at(t0 + Duration::from_secs(secs)).remove(0);
        assert_eq!(at(0).presence, "online");
        assert_eq!(at(74).presence, "online");
        // 75 seconds without a signal: unknown, but the last sample and its age stay.
        let quiet = at(75);
        assert_eq!(quiet.presence, "unknown");
        assert!(quiet.age.unwrap() >= Duration::from_secs(75));
        assert_eq!(quiet.metrics.unwrap().sessions, 3);
        assert_eq!(at(299).presence, "unknown");
        // 300 seconds: offline, still with the last valid sample and a growing age.
        let gone = at(300);
        assert_eq!(gone.presence, "offline");
        assert!(gone.age.unwrap() >= Duration::from_secs(300));
        assert_eq!(gone.metrics.unwrap().mem_available_mib, 9_000);
        assert!(at(900).age.unwrap() > gone.age.unwrap());
    }

    #[test]
    fn memory_nobody_measured_is_unknown_and_not_zero() {
        let of = |total, available| {
            Metrics {
                sessions: 1,
                mem_total_mib: total,
                mem_available_mib: available,
            }
            .memory_mib()
        };
        assert_eq!(of(0, 0), None);
        assert_eq!(of(8_000, 9_000), None);
        // A machine with nothing left did measure it.
        assert_eq!(of(8_000, 0), Some((8_000, 0)));
    }

    #[test]
    fn a_member_that_comes_back_replaces_its_row_instead_of_adding_one() {
        let (net, bob, _, _, _) = authority_with_member_and_spy();
        for round in 0..50 {
            net.handle(&bob, signal(round));
            // Cut: it goes quiet for a long while.
            let later = std::time::Instant::now() + Duration::from_secs(400);
            assert_eq!(net.fleet_at(later).len(), 1);
            assert_eq!(net.fleet_at(later)[0].presence, "offline");
        }
        // Recover: one row, online, with the newest sample.
        net.handle(&bob, signal(99));
        let rows = net.fleet();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            (rows[0].presence, rows[0].metrics.unwrap().sessions),
            ("online", 99)
        );
    }

    #[test]
    fn only_members_are_believed_and_a_removed_member_leaves_the_fleet() {
        let (net, bob, _, _, _) = authority_with_member_and_spy();
        let stranger = id(&SecretKey::generate());
        net.handle(&stranger, signal(7));
        net.handle(&bob, signal(1));
        let rows = net.fleet();
        assert_eq!(rows.len(), 1, "a stranger got a row");
        assert_eq!(rows[0].id, bob);
        net.remove(&bob).unwrap();
        assert!(net.fleet().is_empty());
        // Its old sample is not shown again if it were re-added: removed ids never return.
        assert!(net.invite(&bob).is_err());
    }

    #[test]
    fn a_heartbeat_carries_only_load_and_goes_to_every_member() {
        let (net, bob, sent, _, _) = authority_with_member_and_spy();
        // Without a source of figures nothing is sent.
        net.heartbeat();
        assert!(sent.lock().unwrap().is_empty());
        net.set_sample(Box::new(|| Metrics {
            sessions: 2,
            mem_total_mib: 8_000,
            mem_available_mib: 5_000,
        }));
        net.heartbeat();
        assert_eq!(
            sent.lock().unwrap().clone(),
            vec![(bob, "signal".to_string())]
        );
    }

    /// An authority with an open invitation, and the token of that invitation.
    fn authority_pairing() -> (Arc<Network>, SecretKey, String) {
        let key = SecretKey::generate();
        let (net, _) = open(&key, None);
        net.create("net-1").unwrap();
        let line = net.pair().unwrap();
        let token = Invitation::decode(&line).unwrap().token;
        (net, key, token)
    }

    fn asks(net: &Network, token: &str, who: &SecretKey) -> Vec<PeerMessage> {
        decode(&net.handle(
            &id(who),
            PeerMessage::Join {
                token: token.into(),
                member: id(who),
            },
        ))
    }

    #[test]
    fn a_request_with_an_open_invitation_waits_for_a_person_and_shows_the_code_both_sides_compute()
    {
        let (net, key, token) = authority_pairing();
        let bob = SecretKey::generate();
        let answer = asks(&net, &token, &bob);
        let want = pairing_code(&token, &id(&key), &id(&bob));
        assert!(
            matches!(answer.as_slice(), [PeerMessage::Pending { code }] if *code == want),
            "{answer:?}"
        );
        // Waiting adds nobody and spends nothing.
        assert_eq!(net.status().members.len(), 1);
        let rows = net.pending();
        assert_eq!(
            (rows[0].member.as_str(), rows[0].code.as_str()),
            (id(&bob).as_str(), want.as_str())
        );
        // Asking again replaces the request instead of piling up.
        asks(&net, &token, &bob);
        assert_eq!(net.pending().len(), 1);
        // A machine cannot ask in the name of another, and a wrong token gets a refusal.
        let mallory = SecretKey::generate();
        let forged = decode(&net.handle(
            &id(&mallory),
            PeerMessage::Join {
                token: token.clone(),
                member: id(&bob),
            },
        ));
        assert!(matches!(forged.as_slice(), [PeerMessage::Rejected { .. }]));
        let wrong = asks(&net, "not-a-token", &mallory);
        assert!(matches!(wrong.as_slice(), [PeerMessage::Rejected { .. }]));
        assert_eq!(net.pending().len(), 1);
    }

    #[test]
    fn approving_adds_only_the_machine_chosen_and_voids_the_rest() {
        let (net, _, token) = authority_pairing();
        let (bob, carol) = (SecretKey::generate(), SecretKey::generate());
        asks(&net, &token, &bob);
        asks(&net, &token, &carol);
        assert_eq!(net.pending().len(), 2);
        // Nothing matches a code that nobody shows; a short id prefix is not enough.
        assert!(net.approve("123-456").is_err());
        assert!(net.approve(&id(&bob)[..5]).is_err());
        assert_eq!(net.status().members.len(), 1);
        // By code, or by enough of the id.
        let code = net
            .pending()
            .into_iter()
            .find(|p| p.member == id(&bob))
            .unwrap()
            .code;
        let status = net.approve(&code).unwrap();
        assert_eq!(
            (status.epoch, status.members.contains(&id(&bob))),
            (2, true)
        );
        assert!(!status.members.contains(&id(&carol)));
        assert!(
            net.pending().is_empty(),
            "the spent invitation voided the other request"
        );
        // The invitation is spent: Carol cannot use it again.
        let again = asks(&net, &token, &carol);
        assert!(matches!(again.as_slice(), [PeerMessage::Rejected { .. }]));
    }

    #[test]
    fn pairing_binds_the_decision_to_both_id_and_code() {
        let (net, _, token) = authority_pairing();
        let (bob, carol) = (SecretKey::generate(), SecretKey::generate());
        asks(&net, &token, &bob);
        asks(&net, &token, &carol);
        // Exercise a code collision without depending on random keys producing one.
        let code = net.pending()[0].code.clone();
        net.pending.lock().unwrap()[1].code = code.clone();
        assert!(net.approve(&code).is_err());
        assert!(net.deny(&format!("{}@{code}", &id(&bob)[..12])).is_err());
        let reviewed = format!("{}@{code}", id(&bob));
        net.deny(&reviewed).unwrap();
        assert!(net.approve(&reviewed).is_err());
        assert!(net.approve(&format!("{}@wrong", id(&carol))).is_err());
        assert_eq!(net.status().epoch, 1);
        let status = net.approve(&format!("{}@{code}", id(&carol))).unwrap();
        assert!(status.members.contains(&id(&carol)));
        assert!(!status.members.contains(&id(&bob)));
    }

    #[test]
    fn pairing_expires_with_the_invitation_even_for_a_fresh_request() {
        let (net, key, token) = authority_pairing();
        let bob = SecretKey::generate();
        asks(&net, &token, &bob);
        let reviewed = format!("{}@{}", id(&bob), net.pending()[0].code);
        // Advance the invitation to its deadline without sleeping or aging the row.
        {
            let mut role = net.lock();
            let Role::Authority(authority) = &*role else {
                unreachable!()
            };
            let mut state = authority.state();
            state.invites[0].2 = now();
            *role = Role::Authority(Authority::restore(key, state).unwrap());
        }
        assert!(net.approve(&reviewed).is_err());
        assert!(net.pending().is_empty());
        assert_eq!(net.status().epoch, 1);
        assert!(matches!(
            asks(&net, &token, &bob).as_slice(),
            [PeerMessage::Rejected { .. }]
        ));
    }

    #[test]
    fn denying_leaves_the_invitation_usable_for_the_right_machine() {
        let (net, _, token) = authority_pairing();
        let (bob, carol) = (SecretKey::generate(), SecretKey::generate());
        asks(&net, &token, &bob);
        asks(&net, &token, &carol);
        assert_eq!(net.deny(&id(&carol)[..12]).unwrap().epoch, 1);
        assert_eq!(net.pending().len(), 1);
        // The invitation still works for the right machine.
        let code = net.pending()[0].code.clone();
        assert_eq!(net.approve(&code).unwrap().epoch, 2);
    }

    #[test]
    fn requests_are_bounded_and_only_an_authority_can_pair() {
        let (net, _, token) = authority_pairing();
        for _ in 0..16 {
            asks(&net, &token, &SecretKey::generate());
        }
        assert_eq!(net.pending().len(), 16);
        let over = asks(&net, &token, &SecretKey::generate());
        assert!(matches!(over.as_slice(), [PeerMessage::Rejected { .. }]));
        assert_eq!(net.pending().len(), 16);
        // A member or a machine in no network has nobody to pair.
        let (alone, _) = open(&SecretKey::generate(), None);
        assert!(alone.pair().is_err());
        assert!(alone.approve("123-456").is_err());
    }

    #[test]
    fn a_joining_machine_learns_why_it_was_turned_away_only_from_its_authority() {
        let (net, key, token) = authority_pairing();
        let bob = SecretKey::generate();
        let (b, _) = open(&bob, None);
        let line = net.pair().unwrap();
        let invitation = Invitation::decode(&line).unwrap();
        let _ = token;
        *b.lock() = Role::Joining(invitation);
        // Anyone else saying no changes nothing.
        b.handle(
            &id(&SecretKey::generate()),
            PeerMessage::Rejected {
                rejection: Rejection::Join {
                    detail: "nope".into(),
                },
            },
        );
        assert_eq!(b.status().role, "joining");
        // The authority's refusal ends the attempt and is kept for the person to read.
        b.handle(
            &id(&key),
            PeerMessage::Rejected {
                rejection: Rejection::Join {
                    detail: "denied by the authority".into(),
                },
            },
        );
        assert_eq!(b.status().role, "none");
        assert_eq!(
            b.refusal.lock().unwrap().as_deref(),
            Some("denied by the authority")
        );
    }

    #[test]
    fn joining_looks_for_the_authority_at_the_relays_of_the_invitation_too() {
        let (authority, authority_id) = {
            let key = SecretKey::generate();
            let id = id(&key);
            let net = Network::open(
                key,
                None,
                vec![
                    "https://relay.example.com".into(),
                    "http://not-https".into(),
                ],
                Box::new(|_| Ok(())),
            )
            .unwrap();
            net.create("net-1").unwrap();
            (net, id)
        };
        let bob = SecretKey::generate();
        let line = authority.invite(&id(&bob)).unwrap();
        let joiner = Network::open(bob, None, vec![], Box::new(|_| Ok(()))).unwrap();
        let spy = Spy::default();
        let hints = spy.hints.clone();
        let (link, _inbox) = Net::start(spy, crate::net::Limits::default()).unwrap();
        joiner.attach(Arc::new(link), vec![]);
        // Nobody answers, so the attempt times out; what matters is where it looked first.
        assert!(joiner.join(&line, Duration::from_millis(50)).is_err());
        let seen = hints.lock().unwrap().clone();
        let at = seen
            .iter()
            .find(|(peer, _)| *peer == authority_id)
            .expect("the authority was never hinted");
        assert!(
            at.1.contains(&"https://relay.example.com".to_string()),
            "{at:?}"
        );
        assert!(!at.1.iter().any(|h| h.starts_with("http://")), "{at:?}");
    }

    #[test]
    fn member_remembers_invitation_and_peer_relays_across_a_restart_with_another_relay() {
        let auth_key = SecretKey::generate();
        let auth_id = id(&auth_key);
        let authority = Network::open(
            SecretKey::from_bytes(&auth_key.to_bytes()),
            None,
            vec!["https://relay-1.example.com".into()],
            Box::new(|_| Ok(())),
        )
        .unwrap();
        authority.create("net-1").unwrap();
        let spy_a = Spy::default();
        let (link_a, _inbox_a) = Net::start(spy_a, crate::net::Limits::default()).unwrap();
        authority.attach(Arc::new(link_a), vec!["10.0.0.1:7000".into()]);

        let bob_key = SecretKey::generate();
        let bob_id = id(&bob_key);
        let line = authority.invite(&bob_id).unwrap();
        let invitation = Invitation::decode(&line).unwrap();
        let joined_frames = authority.handle(
            &bob_id,
            PeerMessage::Join {
                token: invitation.token.clone(),
                member: bob_id.clone(),
            },
        );
        let Some(PeerMessage::Joined { payload, signature }) =
            decode(&joined_frames).into_iter().next()
        else {
            panic!("expected joined");
        };

        let saved_log = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = saved_log.clone();
        let bob = Network::open(
            SecretKey::from_bytes(&bob_key.to_bytes()),
            None,
            vec!["https://relay-1.example.com".into()],
            Box::new(move |s| {
                sink.lock().unwrap().push(s.to_owned());
                Ok(())
            }),
        )
        .unwrap();
        *bob.lock() = Role::Joining(invitation);
        // Accepting Joined saves the authority's relays and immediately announces our route back.
        let reply = bob.handle(&auth_id, PeerMessage::Joined { payload, signature });
        assert!(
            matches!(
                decode(&reply).as_slice(),
                [PeerMessage::Route { relays, .. }] if relays == &vec!["https://relay-1.example.com".to_string()]
            ),
            "expected immediate route back to authority, got {:?}",
            decode(&reply)
        );
        let saved = saved_log
            .lock()
            .unwrap()
            .last()
            .cloned()
            .expect("member state was saved");

        // Bob restarts on relay-2 only, dropping relay-1 from its own config: it still hints
        // relay-1 for the authority so it can reach A and announce relay-2 (#426).
        let restarted = Network::open(
            SecretKey::from_bytes(&bob_key.to_bytes()),
            Some(&saved),
            vec!["https://relay-2.example.com".into()],
            Box::new(|_| Ok(())),
        )
        .unwrap();
        let spy_b = Spy::default();
        let hints_b = spy_b.hints.clone();
        let (link_b, _inbox_b) = Net::start(spy_b, crate::net::Limits::default()).unwrap();
        restarted.attach(Arc::new(link_b), vec!["10.0.0.2:7000".into()]);
        restarted
            .link
            .get()
            .unwrap()
            .0
            .settle(Duration::from_secs(5));
        let seen = hints_b.lock().unwrap().clone();
        assert_eq!(
            seen,
            vec![(
                auth_id.clone(),
                vec![
                    "https://relay-1.example.com".to_string(),
                    "10.0.0.1:7000".to_string()
                ]
            )]
        );
    }

    #[test]
    fn repeated_route_retries_a_failed_write_until_it_is_saved() {
        let (mut net, peer, _, _, _) = authority_with_member_and_spy();
        let writes = Arc::new(Mutex::new(Vec::new()));
        let sink = writes.clone();
        Arc::get_mut(&mut net).unwrap().persist = Box::new(move |state| {
            let mut attempts = sink.lock().unwrap();
            attempts.push(state.to_owned());
            if attempts.len() == 1 {
                return Err(io::Error::other("temporary write failure"));
            }
            Ok(())
        });

        let relay = "https://new-relay.example.com";
        for expected_attempts in [1, 2, 2] {
            net.handle_route(&peer, vec![relay.into()], vec![]);
            assert_eq!(writes.lock().unwrap().len(), expected_attempts);
        }
        let saved: serde_json::Value = serde_json::from_str(&writes.lock().unwrap()[1]).unwrap();
        assert_eq!(saved["peer_hints"][&peer], serde_json::json!([relay]));
    }

    #[test]
    fn authority_persists_peer_routes_without_redundant_writes_and_prunes_removed_members() {
        let auth_key = SecretKey::generate();
        let bob_key = SecretKey::generate();
        let bob_id = id(&bob_key);
        let saved_log = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = saved_log.clone();
        let authority = Network::open(
            SecretKey::from_bytes(&auth_key.to_bytes()),
            None,
            vec!["https://relay-1.example.com".into()],
            Box::new(move |s| {
                sink.lock().unwrap().push(s.to_owned());
                Ok(())
            }),
        )
        .unwrap();
        authority.create("net-1").unwrap();
        let line = authority.invite(&bob_id).unwrap();
        let token = Invitation::decode(&line).unwrap().token;
        authority.handle(
            &bob_id,
            PeerMessage::Join {
                token,
                member: bob_id.clone(),
            },
        );
        let writes_before = saved_log.lock().unwrap().len();
        authority.handle(
            &bob_id,
            PeerMessage::Route {
                relays: vec!["https://relay-bob.example.com".into()],
                addresses: vec!["10.0.0.9:7000".into()],
            },
        );
        assert_eq!(saved_log.lock().unwrap().len(), writes_before + 1);
        // Repeating the same route does not rewrite disk every minute.
        authority.handle(
            &bob_id,
            PeerMessage::Route {
                relays: vec!["https://relay-bob.example.com".into()],
                addresses: vec!["10.0.0.9:7000".into()],
            },
        );
        assert_eq!(saved_log.lock().unwrap().len(), writes_before + 1);

        // Restarting the authority on a different relay restores Bob's remembered route.
        let saved = saved_log.lock().unwrap().last().cloned().unwrap();
        let restarted = Network::open(
            SecretKey::from_bytes(&auth_key.to_bytes()),
            Some(&saved),
            vec!["https://relay-other.example.com".into()],
            Box::new(|_| Ok(())),
        )
        .unwrap();
        let spy = Spy::default();
        let hints = spy.hints.clone();
        let (link, _inbox) = Net::start(spy, crate::net::Limits::default()).unwrap();
        restarted.attach(Arc::new(link), vec![]);
        restarted
            .link
            .get()
            .unwrap()
            .0
            .settle(Duration::from_secs(5));
        assert_eq!(
            hints.lock().unwrap().clone(),
            vec![(
                bob_id.clone(),
                vec![
                    "https://relay-bob.example.com".to_string(),
                    "10.0.0.9:7000".to_string()
                ]
            )]
        );

        // Removing Bob drops its saved route from the persisted state.
        authority.remove(&bob_id).unwrap();
        let after_remove = saved_log.lock().unwrap().last().cloned().unwrap();
        assert!(
            !after_remove.contains("https://relay-bob.example.com"),
            "removed member hints stayed on disk: {after_remove}"
        );
    }

    #[test]
    fn legacy_member_state_still_loads_and_tampered_saved_hints_are_filtered() {
        let bob_key = SecretKey::generate();
        let bob_id = id(&bob_key);
        let (authority, auth_key, text, _) = authority_inviting(&bob_key);
        let auth_id = id(&auth_key);
        let invitation = Invitation::decode(&text).unwrap();
        let joined = authority.handle(
            &bob_id,
            PeerMessage::Join {
                token: invitation.token.clone(),
                member: bob_id.clone(),
            },
        );
        let Some(PeerMessage::Joined { payload, signature }) = decode(&joined).into_iter().next()
        else {
            panic!("expected joined");
        };
        let (b, log) = open(&bob_key, None);
        *b.lock() = Role::Joining(invitation);
        b.handle(&auth_id, PeerMessage::Joined { payload, signature });
        let saved = log.lock().unwrap().last().cloned().unwrap();

        // Simulate a state written by an older version: only `hints`, no `peer_hints`.
        let mut legacy: serde_json::Value = serde_json::from_str(&saved).unwrap();
        legacy.as_object_mut().unwrap().remove("peer_hints");
        legacy["hints"] = serde_json::json!([
            "10.0.0.1:7000",
            "http://insecure.example.com",
            "not-an-addr"
        ]);
        let restored = Network::open(
            SecretKey::from_bytes(&bob_key.to_bytes()),
            Some(&legacy.to_string()),
            vec![],
            Box::new(|_| Ok(())),
        )
        .unwrap();
        let spy = Spy::default();
        let hints = spy.hints.clone();
        let (link, _inbox) = Net::start(spy, crate::net::Limits::default()).unwrap();
        restored.attach(Arc::new(link), vec![]);
        restored
            .link
            .get()
            .unwrap()
            .0
            .settle(Duration::from_secs(5));
        assert_eq!(
            hints.lock().unwrap().clone(),
            vec![(auth_id.clone(), vec!["10.0.0.1:7000".to_string()])]
        );

        // Non-members and bad entries in `peer_hints` are dropped on load.
        let stranger = id(&SecretKey::generate());
        let mut tampered: serde_json::Value = serde_json::from_str(&saved).unwrap();
        tampered["peer_hints"] = serde_json::json!({
            stranger: ["https://evil.example.com"],
            auth_id.clone(): [
                "http://plain.example.com",
                "https://good-1.example.com",
                "https://good-1.example.com",
                "https://bad space",
                "https://good-2.example.com",
                "https://good-3.example.com",
                "https://good-4.example.com",
                "https://good-5.example.com",
                "10.0.0.1:7000"
            ]
        });
        let cleaned = Network::open(
            SecretKey::from_bytes(&bob_key.to_bytes()),
            Some(&tampered.to_string()),
            vec![],
            Box::new(|_| Ok(())),
        )
        .unwrap();
        let spy2 = Spy::default();
        let hints2 = spy2.hints.clone();
        let (link2, _inbox2) = Net::start(spy2, crate::net::Limits::default()).unwrap();
        cleaned.attach(Arc::new(link2), vec![]);
        cleaned.link.get().unwrap().0.settle(Duration::from_secs(5));
        assert_eq!(
            hints2.lock().unwrap().clone(),
            vec![(
                auth_id,
                vec![
                    "https://good-1.example.com".to_string(),
                    "https://good-2.example.com".to_string(),
                    "https://good-3.example.com".to_string(),
                    "https://good-4.example.com".to_string(),
                    "10.0.0.1:7000".to_string(),
                ]
            )]
        );
    }

    #[test]
    fn secondary_never_signs_new_list_or_accepts_older_epoch() {
        let bob_key = SecretKey::generate();
        let bob_id = id(&bob_key);
        let carol_key = SecretKey::generate();
        let carol_id = id(&carol_key);
        let (authority, auth_key, text_bob, _) = authority_inviting(&bob_key);
        let auth_id = id(&auth_key);

        // Epoch 1 snapshot (authority only) before Bob joins.
        let epoch1_signed = match &*authority.lock() {
            Role::Authority(a) => a.current(),
            _ => unreachable!(),
        };

        // Bob joins at epoch 2.
        let inv_bob = Invitation::decode(&text_bob).unwrap();
        let joined_bob = authority.handle(
            &bob_id,
            PeerMessage::Join {
                token: inv_bob.token.clone(),
                member: bob_id.clone(),
            },
        );
        let PeerMessage::Joined {
            payload: p2,
            signature: s2,
        } = serde_json::from_slice(&joined_bob[0].payload).unwrap()
        else {
            panic!("expected Joined for Bob");
        };
        let bob = Network::open(
            SecretKey::from_bytes(&bob_key.to_bytes()),
            None,
            vec!["https://relay-2.example.com".into()],
            Box::new(|_| Ok(())),
        )
        .unwrap();
        *bob.lock() = Role::Joining(inv_bob);
        bob.handle(
            &auth_id,
            PeerMessage::Joined {
                payload: p2.clone(),
                signature: s2.clone(),
            },
        );
        assert_eq!(bob.status().epoch, 2);

        // Secondary Bob can NEVER issue invitations, pair, approve, or remove members.
        assert!(bob.invite(&carol_id).is_err());
        assert!(bob.pair().is_err());
        assert!(bob.remove(&auth_id).is_err());

        // Carol joins at epoch 3.
        let text_carol = authority.invite(&carol_id).unwrap();
        let inv_carol = Invitation::decode(&text_carol).unwrap();
        let joined_carol = authority.handle(
            &carol_id,
            PeerMessage::Join {
                token: inv_carol.token.clone(),
                member: carol_id.clone(),
            },
        );
        let PeerMessage::Joined {
            payload: p3,
            signature: s3,
        } = serde_json::from_slice(&joined_carol[0].payload).unwrap()
        else {
            panic!("expected Joined for Carol");
        };
        // Bob accepts epoch 3.
        bob.handle(
            &auth_id,
            PeerMessage::Membership {
                payload: p3.clone(),
                signature: s3.clone(),
            },
        );
        assert_eq!(bob.status().epoch, 3);
        assert_eq!(bob.conflict_epoch(), None);

        // Secondary Bob rejects an older epoch (rollback to epoch 1) and replies with epoch 3.
        let reply = bob.handle(
            &carol_id,
            PeerMessage::Membership {
                payload: epoch1_signed.payload.clone(),
                signature: epoch1_signed.signature.clone(),
            },
        );
        assert_eq!(bob.status().epoch, 3);
        assert_eq!(bob.conflict_epoch(), None);
        assert_eq!(reply.len(), 1);
        let PeerMessage::Membership {
            payload: forwarded, ..
        } = serde_json::from_slice(&reply[0].payload).unwrap()
        else {
            panic!("expected Bob to reply with latest authority-signed list");
        };
        assert_eq!(forwarded, p3);

        // A forged list signed by secondary Bob's own key is rejected by Carol (single authority).
        let (forged_auth, forged_signed) =
            Authority::create(SecretKey::from_bytes(&bob_key.to_bytes()), "lab").unwrap();
        let _ = forged_auth;
        let carol = Network::open(
            SecretKey::from_bytes(&carol_key.to_bytes()),
            None,
            vec![],
            Box::new(|_| Ok(())),
        )
        .unwrap();
        *carol.lock() = Role::Joining(inv_carol);
        carol.handle(
            &auth_id,
            PeerMessage::Joined {
                payload: p3.clone(),
                signature: s3,
            },
        );
        carol.handle(
            &bob_id,
            PeerMessage::Membership {
                payload: forged_signed.payload,
                signature: forged_signed.signature,
            },
        );
        assert_eq!(carol.status().authority.as_deref(), Some(auth_id.as_str()));
        assert_eq!(carol.status().epoch, 3);
        assert_eq!(carol.conflict_epoch(), None);
    }

    #[test]
    fn membership_conflict_is_persisted_blocks_authority_actions_and_triggers_hook() {
        let bob_key = SecretKey::generate();
        let bob_id = id(&bob_key);
        let carol_id = id(&SecretKey::generate());
        let dave_id = id(&SecretKey::generate());

        // Clone the authority key before creating a split-brain epoch 3.
        let (auth_a, auth_key, text_bob, _) = authority_inviting(&bob_key);
        let auth_id = id(&auth_key);
        let auth_state_at_e1 = match &*auth_a.lock() {
            Role::Authority(a) => a.state(),
            _ => unreachable!(),
        };

        // Branch 1: Bob joins (epoch 2), then Carol joins (epoch 3 with {A, B, C}).
        let inv_bob = Invitation::decode(&text_bob).unwrap();
        let joined_bob = auth_a.handle(
            &bob_id,
            PeerMessage::Join {
                token: inv_bob.token.clone(),
                member: bob_id.clone(),
            },
        );
        let PeerMessage::Joined {
            payload: p2,
            signature: s2,
        } = serde_json::from_slice(&joined_bob[0].payload).unwrap()
        else {
            panic!("expected Joined");
        };
        let saved_bob = Arc::new(Mutex::new(Vec::<String>::new()));
        let saved_bob_clone = saved_bob.clone();
        let bob = Network::open(
            SecretKey::from_bytes(&bob_key.to_bytes()),
            None,
            vec![],
            Box::new(move |s| {
                saved_bob_clone.lock().unwrap().push(s.to_owned());
                Ok(())
            }),
        )
        .unwrap();
        let conflicts = Arc::new(Mutex::new(Vec::<u64>::new()));
        let conflicts_clone = conflicts.clone();
        bob.set_on_conflict(Box::new(move |epoch| {
            conflicts_clone.lock().unwrap().push(epoch);
        }));
        *bob.lock() = Role::Joining(inv_bob);
        bob.handle(
            &auth_id,
            PeerMessage::Joined {
                payload: p2,
                signature: s2,
            },
        );
        let inv_carol = Invitation::decode(&auth_a.invite(&carol_id).unwrap()).unwrap();
        let joined_carol = auth_a.handle(
            &carol_id,
            PeerMessage::Join {
                token: inv_carol.token,
                member: carol_id.clone(),
            },
        );
        let PeerMessage::Joined {
            payload: p3_a,
            signature: s3_a,
        } = serde_json::from_slice(&joined_carol[0].payload).unwrap()
        else {
            panic!("expected Joined");
        };
        bob.handle(
            &auth_id,
            PeerMessage::Membership {
                payload: p3_a.clone(),
                signature: s3_a,
            },
        );
        assert_eq!(bob.status().epoch, 3);
        assert_eq!(bob.conflict_epoch(), None);

        // Branch 2: same authority key restores epoch 1, admits Bob (epoch 2), then admits Dave
        // (conflicting epoch 3 with {A, B, D} instead of {A, B, C}).
        let split_auth = Authority::restore(
            SecretKey::from_bytes(&auth_key.to_bytes()),
            auth_state_at_e1,
        )
        .unwrap();
        let inv_bob2 = split_auth.invite(&bob_id, now()).unwrap();
        let _ = split_auth.join(&inv_bob2.token, &bob_id, now()).unwrap();
        let inv_dave = split_auth.invite(&dave_id, now()).unwrap();
        let conflict_e3 = split_auth.join(&inv_dave.token, &dave_id, now()).unwrap();

        // Bob observes the conflicting epoch 3 list.
        bob.handle(
            &auth_id,
            PeerMessage::Membership {
                payload: conflict_e3.payload.clone(),
                signature: conflict_e3.signature.clone(),
            },
        );
        assert_eq!(bob.conflict_epoch(), Some(3));
        assert_eq!(bob.status().conflict_epoch, Some(3));
        assert_eq!(conflicts.lock().unwrap().as_slice(), &[3]);
        // Valid list was NOT overwritten.
        assert!(bob.status().members.contains(&carol_id));
        assert!(!bob.status().members.contains(&dave_id));

        // Persisted conflict survives restart.
        let persisted = saved_bob.lock().unwrap().last().cloned().unwrap();
        let restored = Network::open(
            SecretKey::from_bytes(&bob_key.to_bytes()),
            Some(&persisted),
            vec![],
            Box::new(|_| Ok(())),
        )
        .unwrap();
        assert_eq!(restored.conflict_epoch(), Some(3));

        // Authority itself also blocks new invites/pairings if it sees a conflicting epoch.
        auth_a.handle(
            &bob_id,
            PeerMessage::Membership {
                payload: conflict_e3.payload,
                signature: conflict_e3.signature,
            },
        );
        assert_eq!(auth_a.conflict_epoch(), Some(3));
        assert!(
            auth_a
                .invite(&id(&SecretKey::generate()))
                .unwrap_err()
                .to_string()
                .contains("membership conflict")
        );
        assert!(
            auth_a
                .pair()
                .unwrap_err()
                .to_string()
                .contains("membership conflict")
        );
    }

    #[test]
    fn failover_backoff_starts_at_five_seconds_and_announces_secondary_relay_route() {
        assert_eq!(backoff_for(0), Duration::from_secs(5));
        assert_eq!(backoff_for(1), Duration::from_secs(15));
        assert_eq!(backoff_for(2), Duration::from_secs(30));
        assert_eq!(backoff_for(6), Duration::from_secs(600));
        assert_eq!(backoff_for(99), Duration::from_secs(600));

        // Peer starts with two relays [primary, secondary] and switches to announcing [secondary].
        let bob_key = SecretKey::generate();
        let bob_id = id(&bob_key);
        let (authority, auth_key, text, _) = authority_inviting(&bob_key);
        let auth_id = id(&auth_key);
        let inv = Invitation::decode(&text).unwrap();
        let joined = authority.handle(
            &bob_id,
            PeerMessage::Join {
                token: inv.token.clone(),
                member: bob_id.clone(),
            },
        );
        let PeerMessage::Joined { payload, signature } =
            serde_json::from_slice(&joined[0].payload).unwrap()
        else {
            panic!("expected Joined");
        };
        let bob = Network::open(
            SecretKey::from_bytes(&bob_key.to_bytes()),
            None,
            vec!["https://relay-secondary.example.com".into()],
            Box::new(|_| Ok(())),
        )
        .unwrap();
        *bob.lock() = Role::Joining(inv);
        let reply = bob.handle(&auth_id, PeerMessage::Joined { payload, signature });
        let PeerMessage::Route { relays, .. } = serde_json::from_slice(&reply[0].payload).unwrap()
        else {
            panic!("expected Route message advertising secondary relay");
        };
        assert_eq!(relays, vec!["https://relay-secondary.example.com"]);

        // Put Bob in backoff on authority, then deliver Bob's new secondary relay route:
        // backoff must clear immediately so failover does not wait.
        authority.backoff.lock().unwrap().insert(
            bob_id.clone(),
            (std::time::Instant::now() + Duration::from_secs(30), 2),
        );
        let spy = Spy::default();
        let hints = spy.hints.clone();
        let (link, _inbox) = Net::start(spy, crate::net::Limits::default()).unwrap();
        authority.attach(Arc::new(link), vec![]);
        authority.handle(
            &bob_id,
            PeerMessage::Route {
                relays: vec!["https://relay-secondary.example.com".into()],
                addresses: vec![],
            },
        );
        authority
            .link
            .get()
            .unwrap()
            .0
            .settle(Duration::from_secs(5));
        assert!(!authority.backoff.lock().unwrap().contains_key(&bob_id));
        assert_eq!(
            hints.lock().unwrap().last().cloned(),
            Some((
                bob_id,
                vec!["https://relay-secondary.example.com".to_string()]
            ))
        );
    }
}
