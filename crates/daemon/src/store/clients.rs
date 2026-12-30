//! Client installations live outside peer membership. A single writer serializes
//! grant changes with redemption and the rate limiter, including across restart.
use super::{Store, peers::valid_peer};
use poimen_protocol::clients::{Answer, Grant, Manage, Right, State};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub(super) const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS external_clients(
        endpoint TEXT PRIMARY KEY, workspace TEXT NOT NULL, grant_id TEXT NOT NULL UNIQUE,
        body TEXT NOT NULL, verifier TEXT
    ) STRICT;
    CREATE TABLE IF NOT EXISTS client_attempts(endpoint TEXT NOT NULL, at_ms INTEGER NOT NULL) STRICT;
";

type Result<T> = std::result::Result<T, &'static str>;
const INVITE_MS: u64 = 15 * 60_000;
const LEASE_MS: u64 = 5 * 60_000;

/// The operator sends only this verifier over the local control protocol.
pub fn client_verifier(code: &str) -> String {
    format!("{:x}", Sha256::digest(code.as_bytes()))
}

fn decode(body: String, now: u64) -> Result<Grant> {
    let mut grant: Grant = serde_json::from_str(&body).map_err(|_| "internal")?;
    if grant.state != State::Revoked && now >= grant.expires_ms {
        grant.state = State::Expired;
    }
    Ok(grant)
}

fn lookup(db: &Connection, endpoint: &str, now: u64) -> Result<Option<Grant>> {
    db.query_row(
        "SELECT body FROM external_clients WHERE endpoint=?1",
        [endpoint],
        |r| r.get(0),
    )
    .optional()
    .map_err(|_| "internal")?
    .map(|s| decode(s, now))
    .transpose()
}

fn save(db: &Connection, g: &Grant, verifier: Option<&str>) -> Result<()> {
    let body = serde_json::to_string(g).map_err(|_| "internal")?;
    db.execute(
        "INSERT INTO external_clients VALUES(?1,?2,?3,?4,?5)
         ON CONFLICT(endpoint) DO UPDATE SET workspace=excluded.workspace,
         grant_id=excluded.grant_id,body=excluded.body,verifier=excluded.verifier",
        params![g.endpoint, g.workspace, g.id.to_string(), body, verifier],
    )
    .map_err(|_| "internal")?;
    Ok(())
}

impl Store {
    pub(crate) fn manage_client(
        &mut self,
        workspace: &str,
        host: Option<&str>,
        command: Manage,
        now: u64,
    ) -> Result<Vec<Grant>> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| "internal")?;
        let grant = match command {
            Manage::List => {
                let mut q = tx.prepare(
                    "SELECT body FROM external_clients WHERE workspace=?1 AND json_extract(body,'$.state')!='revoked' ORDER BY endpoint"
                ).map_err(|_| "internal")?;
                let rows = q
                    .query_map([workspace], |r| r.get(0))
                    .map_err(|_| "internal")?;
                return rows
                    .map(|v| decode(v.map_err(|_| "internal")?, now))
                    .collect();
            }
            Manage::Invite {
                endpoint,
                rights,
                verifier,
            } => {
                let host = host.ok_or("clients_disabled")?;
                if !valid_peer(&endpoint)
                    || endpoint == host
                    || !valid_peer(&verifier)
                    || rights.is_empty()
                    || rights.len() > 8
                    || rights
                        .iter()
                        .enumerate()
                        .any(|(i, r)| rights[..i].contains(r))
                {
                    return Err("invalid_request");
                }
                let old = lookup(&tx, &endpoint, now)?;
                if old.as_ref().is_some_and(|g| g.state != State::Expired) {
                    return Err("conflict");
                }
                // The live directory always fits a control frame. Old revocations
                // remain tombstones so a lost key cannot be invited again.
                tx.execute(
                    "DELETE FROM external_clients WHERE workspace=?1
                     AND json_extract(body,'$.expires_ms')<=?2 AND json_extract(body,'$.state')!='revoked'",
                    params![workspace,now],
                ).map_err(|_| "internal")?;
                let count: u64 = tx.query_row(
                    "SELECT count(*) FROM external_clients WHERE workspace=?1 AND json_extract(body,'$.state')!='revoked'",
                    [workspace], |r| r.get(0),
                ).map_err(|_| "internal")?;
                if count >= 64 {
                    return Err("quota_exceeded");
                }
                let grant = Grant {
                    id: Uuid::now_v7(),
                    endpoint,
                    host: host.into(),
                    workspace: workspace.into(),
                    rights,
                    state: State::Pending,
                    version: old.map_or(1, |g| g.version + 1),
                    expires_ms: now.saturating_add(INVITE_MS),
                };
                save(&tx, &grant, Some(&verifier))?;
                grant
            }
            Manage::Revoke { id } => {
                let body = tx
                    .query_row(
                        "SELECT body FROM external_clients WHERE workspace=?1 AND grant_id=?2",
                        params![workspace, id.to_string()],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|_| "internal")?
                    .ok_or("not_found")?;
                let mut g = decode(body, now)?;
                if g.state != State::Revoked {
                    g.state = State::Revoked;
                    g.version += 1;
                    save(&tx, &g, None)?;
                }
                g
            }
        };
        tx.commit().map_err(|_| "internal")?;
        Ok(vec![grant])
    }

    pub(crate) fn pair_client(
        &mut self,
        host: &str,
        endpoint: &str,
        code: &str,
        now: u64,
    ) -> Result<Answer> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| "internal")?;
        tx.execute("DELETE FROM client_attempts WHERE at_ms+60000<=?1", [now])
            .map_err(|_| "internal")?;
        let (all, own): (u64, u64) = tx
            .query_row(
                "SELECT count(*),count(CASE WHEN endpoint=?1 THEN 1 END) FROM client_attempts",
                [endpoint],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(|_| "internal")?;
        if all >= 64 || own >= 5 {
            return Ok(Answer::Limited);
        }
        tx.execute(
            "INSERT INTO client_attempts VALUES(?1,?2)",
            params![endpoint, now],
        )
        .map_err(|_| "internal")?;
        let result = if valid_peer(code)
            && let Some(mut g) = lookup(&tx, endpoint, now)?
            && g.host == host
            && g.state == State::Pending
            && tx
                .execute(
                    "UPDATE external_clients SET verifier=NULL WHERE endpoint=?1 AND verifier=?2",
                    params![endpoint, client_verifier(code)],
                )
                .map_err(|_| "internal")?
                == 1
        {
            g.state = State::Active;
            g.expires_ms = now.saturating_add(LEASE_MS);
            save(&tx, &g, None)?;
            Answer::Granted { grant: g }
        } else {
            Answer::Denied
        };
        tx.commit().map_err(|_| "internal")?;
        Ok(result)
    }

    /// Moves whenever a grant is invited, paired, replaced or revoked, never on a mere use, so an
    /// open terminal looks at its access again only when it may have changed.
    pub(crate) fn client_epoch(&self) -> Result<u64> {
        self.conn
            .query_row(
                "SELECT count(*)+coalesce(sum(json_extract(body,'$.version')),0)
                 +coalesce(sum(json_extract(body,'$.state')='revoked'),0) FROM external_clients",
                [],
                |r| r.get::<_, i64>(0),
            )
            .map(|n| n as u64)
            .map_err(|_| "internal")
    }

    /// Each use renews the lease, so an idle or lost client expires on its own.
    pub(crate) fn authorize_client(
        &mut self,
        host: &str,
        endpoint: &str,
        workspace: &str,
        rights: &[Right],
        now: u64,
    ) -> Result<Grant> {
        let mut grant = lookup(&self.conn, endpoint, now)?
            .filter(|g| {
                g.state == State::Active
                    && g.host == host
                    && g.workspace == workspace
                    && rights.iter().all(|r| g.rights.contains(r))
            })
            .ok_or("forbidden")?;
        grant.expires_ms = now.saturating_add(LEASE_MS);
        save(&self.conn, &grant, None)?;
        Ok(grant)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn store() -> Store {
        let conn = Connection::open_in_memory().unwrap();
        Store::initialize(&conn).unwrap();
        Store {
            conn,
            _writer: std::fs::File::open(".").unwrap(),
            mailbox_writes: Default::default(),
        }
    }
    fn invite(db: &mut Store) -> Grant {
        db.manage_client(
            "w1",
            Some("host"),
            Manage::Invite {
                endpoint: "a".repeat(64),
                rights: vec![Right::Admin],
                verifier: client_verifier(&"b".repeat(64)),
            },
            0,
        )
        .unwrap()
        .remove(0)
    }
    #[test]
    fn redemption_is_bound_single_use_and_expires() {
        let mut db = store();
        let g = invite(&mut db);
        let code = "b".repeat(64);
        let ep = &g.endpoint;
        assert!(matches!(
            db.pair_client("host", &"c".repeat(64), &code, 0),
            Ok(Answer::Denied)
        ));
        assert!(matches!(
            db.pair_client("host", ep, &"d".repeat(64), 0),
            Ok(Answer::Denied)
        ));
        assert!(matches!(
            db.pair_client("other", ep, &code, 0),
            Ok(Answer::Denied)
        ));
        assert!(matches!(
            db.pair_client("host", ep, &code, 1),
            Ok(Answer::Granted { .. })
        ));
        assert!(matches!(
            db.pair_client("host", ep, &code, 1),
            Ok(Answer::Denied)
        ));
        let mut db = store();
        invite(&mut db);
        assert!(matches!(
            db.pair_client("host", ep, &code, 900_000),
            Ok(Answer::Denied)
        ));
    }

    #[test]
    fn admin_is_scoped_and_revocation_survives_replay() {
        let mut db = store();
        let g = invite(&mut db);
        let ep = &g.endpoint;
        let allowed = |db: &mut Store, ws, right, time| {
            db.authorize_client("host", ep, ws, &[right], time).is_ok()
        };
        assert!(!allowed(&mut db, "w1", Right::Admin, 0));
        db.pair_client("host", ep, &"b".repeat(64), 1).unwrap();
        assert!(allowed(&mut db, "w1", Right::Admin, 1));
        assert!(!allowed(&mut db, "w2", Right::Admin, 1));
        assert!(!allowed(&mut db, "w1", Right::Observe, 1));
        // A use renews the lease; five idle minutes end it.
        assert!(allowed(&mut db, "w1", Right::Admin, 299_999));
        assert!(allowed(&mut db, "w1", Right::Admin, 599_998));
        assert!(!allowed(&mut db, "w1", Right::Admin, 899_998));
        for _ in 0..2 {
            let revoked = db
                .manage_client("w1", None, Manage::Revoke { id: g.id }, 2)
                .unwrap();
            assert_eq!(revoked[0].version, g.version + 1);
            assert!(!allowed(&mut db, "w1", Right::Admin, 2));
        }
        assert!(
            db.manage_client(
                "w1",
                Some("host"),
                Manage::Invite {
                    endpoint: ep.clone(),
                    rights: g.rights,
                    verifier: client_verifier(&"c".repeat(64))
                },
                900_001
            )
            .is_err()
        );
    }

    #[test]
    fn throttle_by_identity_and_host_before_redemption() {
        let mut db = store();
        let g = invite(&mut db);
        let code = "b".repeat(64);
        for _ in 0..5 {
            assert!(matches!(
                db.pair_client("host", &g.endpoint, "", 0),
                Ok(Answer::Denied)
            ));
        }
        assert!(matches!(
            db.pair_client("host", &g.endpoint, &code, 0),
            Ok(Answer::Limited)
        ));
        for i in 0..59 {
            assert!(matches!(
                db.pair_client("host", &format!("{i:064x}"), "", 0),
                Ok(Answer::Denied)
            ));
        }
        assert!(matches!(
            db.pair_client("host", &"c".repeat(64), "", 1),
            Ok(Answer::Limited)
        ));
        assert!(matches!(
            db.pair_client("host", &g.endpoint, &code, 60_000),
            Ok(Answer::Granted { .. })
        ));
    }
}
