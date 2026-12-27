//! Durable audit log of autonomy policy decisions (A26 · P25 / #171).
//!
//! Records actor, policy, target host, requested provider, deterministic outcome, and machine-
//! readable violations — NEVER storing tokens, terminal text, or secrets.

use super::{Store, db_err};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::io;
use uuid::Uuid;

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS autonomy_decisions (
    decision_uid         TEXT PRIMARY KEY,
    policy_name          TEXT NOT NULL,
    actor                TEXT NOT NULL,
    host                 TEXT NOT NULL,
    provider             TEXT NOT NULL,
    outcome              TEXT NOT NULL CHECK (outcome IN (
        'authorized', 'awaiting_authorization', 'blocked_disabled', 'blocked_secrets'
    )),
    auto_launch_allowed  INTEGER NOT NULL CHECK (auto_launch_allowed IN (0, 1)),
    provider_substituted INTEGER NOT NULL CHECK (provider_substituted = 0),
    violations_json      TEXT NOT NULL CHECK (json_valid(violations_json)),
    created_at_ms        INTEGER NOT NULL
) STRICT;

CREATE INDEX IF NOT EXISTS idx_autonomy_decisions_policy
    ON autonomy_decisions (policy_name, created_at_ms);
";

/// One persisted audit record for an autonomy policy evaluation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutonomyDecisionRecord {
    pub decision_uid: Uuid,
    pub policy_name: String,
    pub actor: String,
    pub host: String,
    pub provider: String,
    pub outcome: String,
    pub auto_launch_allowed: bool,
    pub provider_substituted: bool,
    pub violations_json: String,
    pub created_at_ms: i64,
}

impl Store {
    /// Persist one autonomy decision into the durable journaled audit log.
    pub fn record_autonomy_decision(&self, rec: &AutonomyDecisionRecord) -> io::Result<()> {
        if rec.provider_substituted {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "autonomy policy must never substitute providers",
            ));
        }
        self.conn
            .execute(
                "INSERT INTO autonomy_decisions
                 (decision_uid, policy_name, actor, host, provider, outcome, auto_launch_allowed, provider_substituted, violations_json, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, ?8, ?9)",
                params![
                    rec.decision_uid.to_string(),
                    rec.policy_name,
                    rec.actor,
                    rec.host,
                    rec.provider,
                    rec.outcome,
                    i64::from(rec.auto_launch_allowed),
                    rec.violations_json,
                    rec.created_at_ms,
                ],
            )
            .map_err(db_err)?;
        Ok(())
    }

    /// List recorded decisions (optionally filtered by `policy_name`) in chronological order.
    pub fn list_autonomy_decisions(
        &self,
        policy_name: Option<&str>,
    ) -> io::Result<Vec<AutonomyDecisionRecord>> {
        let parse = |r: &rusqlite::Row<'_>| -> rusqlite::Result<AutonomyDecisionRecord> {
            let uid_s: String = r.get(0)?;
            let decision_uid =
                Uuid::parse_str(&uid_s).map_err(|_| rusqlite::Error::InvalidQuery)?;
            Ok(AutonomyDecisionRecord {
                decision_uid,
                policy_name: r.get(1)?,
                actor: r.get(2)?,
                host: r.get(3)?,
                provider: r.get(4)?,
                outcome: r.get(5)?,
                auto_launch_allowed: r.get::<_, i64>(6)? != 0,
                provider_substituted: r.get::<_, i64>(7)? != 0,
                violations_json: r.get(8)?,
                created_at_ms: r.get(9)?,
            })
        };
        let mut out = Vec::new();
        if let Some(p) = policy_name {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT decision_uid, policy_name, actor, host, provider, outcome, auto_launch_allowed, provider_substituted, violations_json, created_at_ms
                     FROM autonomy_decisions WHERE policy_name = ?1 ORDER BY created_at_ms ASC, decision_uid ASC",
                )
                .map_err(db_err)?;
            for r in stmt.query_map([p], parse).map_err(db_err)? {
                out.push(r.map_err(db_err)?);
            }
        } else {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT decision_uid, policy_name, actor, host, provider, outcome, auto_launch_allowed, provider_substituted, violations_json, created_at_ms
                     FROM autonomy_decisions ORDER BY created_at_ms ASC, decision_uid ASC",
                )
                .map_err(db_err)?;
            for r in stmt.query_map([], parse).map_err(db_err)? {
                out.push(r.map_err(db_err)?);
            }
        }
        Ok(out)
    }
}
