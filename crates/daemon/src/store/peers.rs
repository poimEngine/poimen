//! What a remote machine may observe (P11a, #154). A grant names one peer, one workspace and,
//! optionally, the resource kinds it may see. The grant decides the `Scope` of every read: a peer
//! can narrow its own selector but never widen it past the grant.
//!
//! One counter, `peer_epoch`, goes up on every change and is part of the scope. A cursor or an open
//! reader made under an older epoch stops working at once, so a revoked or narrowed peer loses its
//! view and cannot keep reading from a cursor it already holds.
use super::{Store, db_err};
use crate::watch::Scope;
use poimen_protocol::terminal::Access;
use poimen_protocol::v2::Selector;
use poimen_protocol::watch::SESSION_KIND;
use rusqlite::params;
use std::io;

/// A peer id is the 64-hex public key of the other machine.
pub fn valid_peer(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerGrant {
    pub peer: String,
    pub workspace: String,
    /// Kinds the peer may see. Empty means every kind of the workspace except `Session`.
    pub kinds: Vec<String>,
}

/// One line of what a peer may do in a workspace: read its resources, use its terminals, or both.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerAccessRow {
    pub peer: String,
    pub workspace: String,
    /// `Some(kinds)` when the peer may read (an empty list means every kind); `None` when it may not.
    pub reads: Option<Vec<String>>,
    pub terminals: Option<Access>,
}

/// Upper bounds for an offered remote quota so a typo cannot overflow or create absurd budgets.
pub const MAX_PEER_QUOTA_MIB: u64 = 16 * 1024 * 1024;
pub const MAX_PEER_QUOTA_SESSIONS: u32 = 1024;

/// Capacity quota offered by this machine to one remote peer (P15a, #159, A23).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerQuota {
    pub peer: String,
    pub memory_mib: u64,
    pub max_sessions: u32,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Denied {
    /// No grant for this peer and workspace.
    NoGrant,
    /// The grant lists kinds and the request names none, or one outside the list.
    Kind,
}

pub(crate) const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS peer_grants (
        peer TEXT NOT NULL, workspace TEXT NOT NULL, kinds TEXT NOT NULL,
        PRIMARY KEY (peer, workspace)
    ) WITHOUT ROWID;
    CREATE TABLE IF NOT EXISTS peer_terminals (
        peer TEXT NOT NULL, workspace TEXT NOT NULL,
        access TEXT NOT NULL CHECK (access IN ('observe','write')),
        PRIMARY KEY (peer, workspace)
    ) WITHOUT ROWID;
    CREATE TABLE IF NOT EXISTS peer_ssh (peer TEXT PRIMARY KEY) WITHOUT ROWID;
    CREATE TABLE IF NOT EXISTS peer_quotas (
        peer TEXT PRIMARY KEY,
        memory_mib INTEGER NOT NULL CHECK (memory_mib > 0),
        max_sessions INTEGER NOT NULL CHECK (max_sessions > 0)
    ) WITHOUT ROWID;
    CREATE TABLE IF NOT EXISTS peer_epoch (id INTEGER PRIMARY KEY CHECK(id=1), epoch INTEGER NOT NULL);
    INSERT OR IGNORE INTO peer_epoch VALUES(1, 1);
";

impl Store {
    /// Grant or replace what `peer` may observe in `workspace`. Bumps the epoch.
    pub fn grant_peer(&self, peer: &str, workspace: &str, kinds: &[String]) -> io::Result<()> {
        if !valid_peer(peer)
            || !valid_name(workspace)
            || kinds.len() > 32
            || !kinds.iter().all(|k| valid_name(k))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid peer grant",
            ));
        }
        let mut kinds = kinds.to_vec();
        kinds.sort();
        kinds.dedup();
        let tx = self.conn.unchecked_transaction().map_err(db_err)?;
        tx.execute(
            "INSERT OR REPLACE INTO peer_grants VALUES(?1,?2,?3)",
            params![peer, workspace, kinds.join(",")],
        )
        .map_err(db_err)?;
        tx.execute("UPDATE peer_epoch SET epoch=epoch+1", [])
            .map_err(db_err)?;
        tx.commit().map_err(db_err)
    }

    /// Withdraw one workspace, or every workspace when `workspace` is `None`. Returns how many
    /// grants went away. The epoch goes up even when nothing matched: a revoke is never silent.
    pub fn revoke_peer(&self, peer: &str, workspace: Option<&str>) -> io::Result<usize> {
        let tx = self.conn.unchecked_transaction().map_err(db_err)?;
        let mut gone = tx
            .execute(
                "DELETE FROM peer_grants WHERE peer=?1 AND (?2 IS NULL OR workspace=?2)",
                params![peer, workspace],
            )
            .map_err(db_err)?;
        gone += tx
            .execute(
                "DELETE FROM peer_terminals WHERE peer=?1 AND (?2 IS NULL OR workspace=?2)",
                params![peer, workspace],
            )
            .map_err(db_err)?;
        gone += tx.execute(
            "DELETE FROM library_permissions WHERE peer=?1 AND (?2 IS NULL OR scope='project/'||?2)",
            params![peer, workspace],
        ).map_err(db_err)?;
        tx.execute("DELETE FROM library_mesh_pending WHERE principal=?1 AND (?2 IS NULL OR scope='project/'||?2)", params![peer, workspace]).map_err(db_err)?;
        // SSH and capacity quotas are per-machine, not per-workspace: only revoking the peer takes them.
        if workspace.is_none() {
            gone += tx
                .execute("DELETE FROM peer_ssh WHERE peer=?1", [peer])
                .map_err(db_err)?;
            gone += tx
                .execute("DELETE FROM peer_quotas WHERE peer=?1", [peer])
                .map_err(db_err)?;
        }
        tx.execute("UPDATE peer_epoch SET epoch=epoch+1", [])
            .map_err(db_err)?;
        tx.commit().map_err(db_err)?;
        Ok(gone)
    }

    /// Let `peer` tunnel to this machine's `sshd`, or take that back. Bumps the epoch, also when
    /// nothing changed: a change is never silent.
    pub fn set_peer_ssh(&self, peer: &str, allow: bool) -> io::Result<()> {
        if !valid_peer(peer) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid peer ssh access",
            ));
        }
        let tx = self.conn.unchecked_transaction().map_err(db_err)?;
        if allow {
            tx.execute("INSERT OR IGNORE INTO peer_ssh VALUES(?1)", [peer])
        } else {
            tx.execute("DELETE FROM peer_ssh WHERE peer=?1", [peer])
        }
        .map_err(db_err)?;
        tx.execute("UPDATE peer_epoch SET epoch=epoch+1", [])
            .map_err(db_err)?;
        tx.commit().map_err(db_err)
    }

    /// Whether `peer` may tunnel to this machine's `sshd`.
    pub fn peer_ssh(&self, peer: &str) -> io::Result<bool> {
        self.conn
            .query_row("SELECT 1 FROM peer_ssh WHERE peer=?1", [peer], |_| Ok(()))
            .map(|()| true)
            .or_else(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => Ok(false),
                e => Err(e),
            })
            .map_err(db_err)
    }

    /// The peers that may tunnel to this machine's `sshd`, or only `peer` if it may.
    pub fn peer_ssh_all(&self, peer: Option<&str>) -> io::Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT peer FROM peer_ssh WHERE (?1 IS NULL OR peer=?1) ORDER BY peer")
            .map_err(db_err)?;
        let rows = stmt.query_map([peer], |r| r.get(0)).map_err(db_err)?;
        rows.collect::<Result<_, _>>().map_err(db_err)
    }

    /// Set the capacity quota offered to `peer` (P15a, #159, A23), or withdraw it with both fields
    /// equal to zero. Bumps `peer_epoch`, also when nothing changed: revocation is never silent.
    pub fn set_peer_quota(&self, peer: &str, memory_mib: u64, max_sessions: u32) -> io::Result<()> {
        let clear = memory_mib == 0 && max_sessions == 0;
        let valid_offer = memory_mib > 0
            && memory_mib <= MAX_PEER_QUOTA_MIB
            && max_sessions > 0
            && max_sessions <= MAX_PEER_QUOTA_SESSIONS;
        if !valid_peer(peer) || (!clear && !valid_offer) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid peer quota",
            ));
        }
        let tx = self.conn.unchecked_transaction().map_err(db_err)?;
        if clear {
            tx.execute("DELETE FROM peer_quotas WHERE peer=?1", [peer])
        } else {
            tx.execute(
                "INSERT OR REPLACE INTO peer_quotas VALUES(?1,?2,?3)",
                params![peer, memory_mib as i64, i64::from(max_sessions)],
            )
        }
        .map_err(db_err)?;
        tx.execute("UPDATE peer_epoch SET epoch=epoch+1", [])
            .map_err(db_err)?;
        tx.commit().map_err(db_err)
    }

    /// Capacity quota offered to `peer`; `None` means zero quota (the default).
    pub fn peer_quota(&self, peer: &str) -> io::Result<Option<PeerQuota>> {
        self.conn
            .query_row(
                "SELECT peer,memory_mib,max_sessions FROM peer_quotas WHERE peer=?1",
                [peer],
                |r| {
                    Ok(PeerQuota {
                        peer: r.get(0)?,
                        memory_mib: r.get::<_, i64>(1)? as u64,
                        max_sessions: r.get::<_, i64>(2)? as u32,
                    })
                },
            )
            .map(Some)
            .or_else(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                e => Err(e),
            })
            .map_err(db_err)
    }

    /// Every peer with a non-zero quota, or only `peer` if it has one.
    pub fn peer_quotas_all(&self, peer: Option<&str>) -> io::Result<Vec<PeerQuota>> {
        let mut stmt = self
            .conn
            .prepare("SELECT peer,memory_mib,max_sessions FROM peer_quotas WHERE (?1 IS NULL OR peer=?1) ORDER BY peer")
            .map_err(db_err)?;
        let rows = stmt
            .query_map([peer], |r| {
                Ok(PeerQuota {
                    peer: r.get(0)?,
                    memory_mib: r.get::<_, i64>(1)? as u64,
                    max_sessions: r.get::<_, i64>(2)? as u32,
                })
            })
            .map_err(db_err)?;
        rows.collect::<Result<_, _>>().map_err(db_err)
    }

    /// Set what `peer` may do in the terminals of `workspace`, or take it back with `None`.
    /// Bumps the epoch, also when nothing changed: a change is never silent.
    pub fn set_peer_terminals(
        &self,
        peer: &str,
        workspace: &str,
        access: Option<Access>,
    ) -> io::Result<()> {
        if !valid_peer(peer) || !valid_name(workspace) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid peer terminal access",
            ));
        }
        let tx = self.conn.unchecked_transaction().map_err(db_err)?;
        match access {
            Some(access) => {
                let name = match access {
                    Access::Observe => "observe",
                    Access::Write => "write",
                };
                tx.execute(
                    "INSERT OR REPLACE INTO peer_terminals VALUES(?1,?2,?3)",
                    params![peer, workspace, name],
                )
            }
            None => tx.execute(
                "DELETE FROM peer_terminals WHERE peer=?1 AND workspace=?2",
                params![peer, workspace],
            ),
        }
        .map_err(db_err)?;
        tx.execute("UPDATE peer_epoch SET epoch=epoch+1", [])
            .map_err(db_err)?;
        tx.commit().map_err(db_err)
    }

    /// What `peer` may do in the terminals of `workspace`; `None` when nothing.
    pub fn peer_terminal_access(&self, peer: &str, workspace: &str) -> io::Result<Option<Access>> {
        let name: Option<String> = self
            .conn
            .query_row(
                "SELECT access FROM peer_terminals WHERE peer=?1 AND workspace=?2",
                params![peer, workspace],
                |r| r.get(0),
            )
            .map(Some)
            .or_else(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                e => Err(e),
            })
            .map_err(db_err)?;
        Ok(name.and_then(|n| match n.as_str() {
            "observe" => Some(Access::Observe),
            "write" => Some(Access::Write),
            _ => None,
        }))
    }

    /// Whether `peer` holds any access at all (reads, terminals, SSH, or offered quota).
    pub fn peer_has_access(&self, peer: &str) -> io::Result<bool> {
        let any: i64 = self
            .conn
            .query_row(
                "SELECT (SELECT COUNT(*) FROM peer_grants WHERE peer=?1) + (SELECT COUNT(*) FROM peer_terminals WHERE peer=?1) + (SELECT COUNT(*) FROM peer_ssh WHERE peer=?1) + (SELECT COUNT(*) FROM peer_quotas WHERE peer=?1) + (SELECT COUNT(*) FROM library_permissions WHERE peer=?1)",
                [peer],
                |r| r.get(0),
            )
            .map_err(db_err)?;
        Ok(any > 0)
    }

    /// Every peer with any access: the machines admitted at start.
    pub fn peers_with_access(&self) -> io::Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT peer FROM peer_grants UNION SELECT peer FROM peer_terminals UNION SELECT peer FROM peer_ssh UNION SELECT peer FROM peer_quotas UNION SELECT peer FROM library_permissions")
            .map_err(db_err)?;
        let rows = stmt.query_map([], |r| r.get(0)).map_err(db_err)?;
        rows.collect::<Result<_, _>>().map_err(db_err)
    }

    /// What each peer may do in each workspace, or only `peer`: one row per peer and workspace,
    /// joining the resource grant and the terminal grant.
    pub fn peer_access_rows(&self, peer: Option<&str>) -> io::Result<Vec<PeerAccessRow>> {
        let mut rows: std::collections::BTreeMap<(String, String), PeerAccessRow> =
            std::collections::BTreeMap::new();
        for g in self.peer_grants_all(peer)? {
            rows.insert(
                (g.peer.clone(), g.workspace.clone()),
                PeerAccessRow {
                    peer: g.peer,
                    workspace: g.workspace,
                    reads: Some(g.kinds),
                    terminals: None,
                },
            );
        }
        let mut stmt = self
            .conn
            .prepare(
                "SELECT peer,workspace,access FROM peer_terminals WHERE (?1 IS NULL OR peer=?1)",
            )
            .map_err(db_err)?;
        let found = stmt
            .query_map([peer], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
            .map_err(db_err)?;
        for row in found {
            let (p, w, a) = row.map_err(db_err)?;
            let access = if a == "write" {
                Access::Write
            } else {
                Access::Observe
            };
            rows.entry((p.clone(), w.clone()))
                .or_insert(PeerAccessRow {
                    peer: p,
                    workspace: w,
                    reads: None,
                    terminals: None,
                })
                .terminals = Some(access);
        }
        Ok(rows.into_values().collect())
    }

    pub fn peer_grants(&self, peer: &str) -> io::Result<Vec<PeerGrant>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT peer,workspace,kinds FROM peer_grants WHERE peer=?1 ORDER BY workspace",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map([peer], |r| {
                let kinds: String = r.get(2)?;
                Ok(PeerGrant {
                    peer: r.get(0)?,
                    workspace: r.get(1)?,
                    kinds: kinds
                        .split(',')
                        .filter(|k| !k.is_empty())
                        .map(str::to_owned)
                        .collect(),
                })
            })
            .map_err(db_err)?;
        rows.collect::<Result<_, _>>().map_err(db_err)
    }

    /// Every grant, or only those of `peer`.
    pub fn peer_grants_all(&self, peer: Option<&str>) -> io::Result<Vec<PeerGrant>> {
        let mut stmt = self
            .conn
            .prepare("SELECT peer,workspace,kinds FROM peer_grants WHERE (?1 IS NULL OR peer=?1) ORDER BY peer,workspace")
            .map_err(db_err)?;
        let rows = stmt
            .query_map([peer], |r| {
                let kinds: String = r.get(2)?;
                Ok(PeerGrant {
                    peer: r.get(0)?,
                    workspace: r.get(1)?,
                    kinds: kinds
                        .split(',')
                        .filter(|k| !k.is_empty())
                        .map(str::to_owned)
                        .collect(),
                })
            })
            .map_err(db_err)?;
        rows.collect::<Result<_, _>>().map_err(db_err)
    }

    pub fn peer_epoch(&self) -> io::Result<u64> {
        self.conn
            .query_row("SELECT epoch FROM peer_epoch WHERE id=1", [], |r| r.get(0))
            .map_err(db_err)
    }

    /// The scope a read for `peer` may use, or why it may not. `origin` is this machine.
    pub fn peer_scope(
        &self,
        peer: &str,
        origin: &str,
        wanted: &Selector,
    ) -> Result<Scope, PeerDenied> {
        let grants = self.peer_grants(peer).map_err(PeerDenied::Store)?;
        let grant = grants
            .iter()
            .find(|g| g.workspace == wanted.workspace)
            .ok_or(PeerDenied::Denied(Denied::NoGrant))?;
        let named = wanted
            .kind
            .as_ref()
            .is_some_and(|k| grant.kinds.contains(k));
        // "Every kind" does not include the terminals: the operator has to name them.
        let terminals = wanted.kind.as_deref() == Some(SESSION_KIND);
        if !named && (terminals || !grant.kinds.is_empty()) {
            return Err(PeerDenied::Denied(Denied::Kind));
        }
        Ok(Scope {
            origin: origin.to_owned(),
            principal: peer.to_owned(),
            permission_epoch: self.peer_epoch().map_err(PeerDenied::Store)?,
            workspace: wanted.workspace.clone(),
            kind: wanted.kind.clone(),
            target: wanted.target.clone(),
            phase: wanted.phase.clone(),
            threads: false,
        })
    }
}

#[derive(Debug)]
pub enum PeerDenied {
    Denied(Denied),
    Store(io::Error),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store(name: &str) -> (Store, std::path::PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("poimen-peer-quota-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("state.db")).unwrap();
        (store, dir)
    }

    #[test]
    fn quota_starts_at_zero_is_strictly_separate_from_other_grants_and_validates_bounds() {
        let (store, dir) = temp_store("separate");
        let peer_a = "a".repeat(64);
        let peer_b = "b".repeat(64);

        // Default quota is zero for every peer.
        assert_eq!(store.peer_quota(&peer_a).unwrap(), None);
        assert!(store.peer_quotas_all(None).unwrap().is_empty());

        // Observation, terminal administration (write), and SSH never grant a capacity quota.
        store.grant_peer(&peer_a, "w1", &[]).unwrap();
        store
            .set_peer_terminals(&peer_a, "w1", Some(Access::Write))
            .unwrap();
        store.set_peer_ssh(&peer_a, true).unwrap();
        assert_eq!(store.peer_quota(&peer_a).unwrap(), None);

        // Conversely, offering a quota to peer_b never grants reads, terminals, or SSH.
        let epoch_before = store.peer_epoch().unwrap();
        store.set_peer_quota(&peer_b, 1024, 2).unwrap();
        assert_eq!(store.peer_epoch().unwrap(), epoch_before + 1);
        assert_eq!(
            store.peer_quota(&peer_b).unwrap(),
            Some(PeerQuota {
                peer: peer_b.clone(),
                memory_mib: 1024,
                max_sessions: 2,
            })
        );
        assert!(store.peer_has_access(&peer_b).unwrap());
        assert!(store.peers_with_access().unwrap().contains(&peer_b));
        assert!(matches!(
            store.peer_scope(
                &peer_b,
                "local",
                &Selector {
                    workspace: "w1".into(),
                    ..Default::default()
                },
            ),
            Err(PeerDenied::Denied(Denied::NoGrant))
        ));
        assert_eq!(store.peer_terminal_access(&peer_b, "w1").unwrap(), None);
        assert!(!store.peer_ssh(&peer_b).unwrap());

        // Invalid inputs are refused without bumping peer_epoch or modifying stored quotas.
        let e = store.peer_epoch().unwrap();
        for (who, mib, sessions) in [
            ("short", 512, 1),
            (&peer_b, 0, 1),
            (&peer_b, 512, 0),
            (&peer_b, MAX_PEER_QUOTA_MIB + 1, 1),
            (&peer_b, 512, MAX_PEER_QUOTA_SESSIONS + 1),
        ] {
            assert_eq!(
                store.set_peer_quota(who, mib, sessions).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
        assert_eq!(store.peer_epoch().unwrap(), e);
        assert_eq!(store.peer_quota(&peer_b).unwrap().unwrap().memory_mib, 1024);

        // Workspace revocation preserves the per-machine quota; full peer revocation removes it.
        store.revoke_peer(&peer_b, Some("w1")).unwrap();
        assert!(store.peer_quota(&peer_b).unwrap().is_some());
        let gone = store.revoke_peer(&peer_b, None).unwrap();
        assert_eq!(gone, 1);
        assert_eq!(store.peer_quota(&peer_b).unwrap(), None);
        assert!(!store.peer_has_access(&peer_b).unwrap());

        // Explicit withdrawal to zero also bumps epoch even when already zero.
        let e2 = store.peer_epoch().unwrap();
        store.set_peer_quota(&peer_b, 0, 0).unwrap();
        assert_eq!(store.peer_epoch().unwrap(), e2 + 1);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
