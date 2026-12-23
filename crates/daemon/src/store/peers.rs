//! What a remote machine may observe (P11a, #154). A grant names one peer, one workspace and,
//! optionally, the resource kinds it may see. The grant decides the `Scope` of every read: a peer
//! can narrow its own selector but never widen it past the grant.
//!
//! One counter, `peer_epoch`, goes up on every change and is part of the scope. A cursor or an open
//! reader made under an older epoch stops working at once, so a revoked or narrowed peer loses its
//! view and cannot keep reading from a cursor it already holds.
use super::{Store, db_err};
use crate::watch::Scope;
use poimen_protocol::v2::Selector;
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
    /// Kinds the peer may see. Empty means every kind of the workspace.
    pub kinds: Vec<String>,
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
        let gone = tx
            .execute(
                "DELETE FROM peer_grants WHERE peer=?1 AND (?2 IS NULL OR workspace=?2)",
                params![peer, workspace],
            )
            .map_err(db_err)?;
        tx.execute("UPDATE peer_epoch SET epoch=epoch+1", [])
            .map_err(db_err)?;
        tx.commit().map_err(db_err)?;
        Ok(gone)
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
        if !grant.kinds.is_empty()
            && !wanted
                .kind
                .as_ref()
                .is_some_and(|k| grant.kinds.contains(k))
        {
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
        })
    }
}

#[derive(Debug)]
pub enum PeerDenied {
    Denied(Denied),
    Store(io::Error),
}
