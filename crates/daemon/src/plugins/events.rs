//! Which session changes one plugin hears about (#177).

use super::{Failure, Host};
use crate::watch::change_key;
use poimen_config::plugins::{Permission, Plugin};
use poimen_protocol::watch::SESSION_KIND;
use poimen_sdk::watch::{Error, Progress, Scope, Source, View};
use serde_json::{Value, json};
use std::collections::{BTreeSet, VecDeque};

/// Events that may wait for one plugin.
pub const MAX_PENDING: usize = 64;

const EXITED: &str = "Exited";

/// One plugin following the sessions of one workspace of this machine.
///
/// An event is a session that was seen in another phase and then exited. Listing never makes
/// one, so rebuilding the view after a lost cursor or a full queue can lose events but cannot
/// repeat them or announce old exits.
pub struct Subscription {
    scope: Scope,
    view: View,
    /// Sessions seen in a phase other than `Exited`.
    live: BTreeSet<String>,
    /// The last change taken into account. An older one is a repetition.
    last: u64,
    pending: VecDeque<Value>,
}

impl Subscription {
    /// `None` when the plugin may not read sessions.
    pub fn new(plugin: &Plugin, origin: &str, workspace: &str) -> Option<Self> {
        plugin
            .permissions
            .contains(&Permission::SessionsRead)
            .then(|| Self {
                scope: Scope {
                    origin: origin.into(),
                    principal: format!("plugin:{}", plugin.id),
                    permission_epoch: 0,
                    workspace: workspace.into(),
                    kind: Some(SESSION_KIND.into()),
                    target: None,
                    phase: None,
                    threads: false,
                },
                view: View::default(),
                live: BTreeSet::new(),
                last: 0,
                pending: VecDeque::new(),
            })
    }

    /// The reader has to be opened with this scope.
    pub fn scope(&self) -> &Scope {
        &self.scope
    }

    pub fn pending(&self) -> usize {
        self.pending.len()
    }

    /// Read one page or change. `false` means there is nothing new. After an error, call again:
    /// it goes on from the last change, or from a new list.
    pub fn poll(&mut self, source: &mut impl Source) -> Result<bool, Error> {
        let progress = self.view.pull(source, &self.scope);
        if matches!(progress, Ok(Progress::Relist) | Err(Error::Forbidden)) {
            self.pending.clear();
        }
        let (seq, key) = self
            .view
            .cursor()
            .and_then(change_key)
            .unwrap_or((self.last, ""));
        match progress? {
            Progress::Idle => return Ok(false),
            Progress::Listing | Progress::Relist => {}
            Progress::Bookmark => self.last = self.last.max(seq),
            Progress::Replaced => {
                self.last = seq;
                self.live = self
                    .view
                    .rows()
                    .iter()
                    .filter(|(_, r)| r.status.phase != EXITED)
                    .map(|(uid, _)| uid.clone())
                    .collect();
            }
            Progress::Changed(_) if seq <= self.last => {}
            Progress::Changed(uid) => {
                self.last = seq;
                match self.view.rows().get(&uid) {
                    Some(r) if r.status.phase != EXITED => {
                        self.live.insert(uid);
                    }
                    Some(_) if self.live.remove(&uid) => {
                        if self.pending.len() == MAX_PENDING {
                            self.pending.clear();
                            self.view.relist();
                        } else {
                            self.pending
                                .push_back(json!({ "key": key, "uid": uid, "phase": EXITED }));
                        }
                    }
                    Some(_) => {}
                    None => {
                        self.live.remove(&uid);
                    }
                }
            }
        }
        Ok(true)
    }

    /// The session of the oldest event.
    pub fn next_uid(&self) -> Option<&str> {
        self.pending.front()?["uid"].as_str()
    }

    /// Give the oldest event to the plugin, once, and return the notice it asks to show.
    pub fn deliver(&mut self, host: &mut Host) -> Result<Option<String>, Failure> {
        match self.pending.pop_front() {
            Some(event) => host.call("session.exited", &event),
            None => Ok(None),
        }
    }
}
