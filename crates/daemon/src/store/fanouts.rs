//! Durable records of fan-outs, one task given to several agents (#628). See
//! `docs/architecture/fanout.md`. Only what the controller must not lose across
//! a restart is kept: file, line and usage counts are computed when read.

use super::{Store, db_err, now_ms};
use poimen_protocol::v2::fanout::{AttemptSpec, AttemptState, ChecksState, FanoutState};
use rusqlite::{OptionalExtension, Row, params, types::Type};
use serde::{Serialize, de::DeserializeOwned};
use std::io;
use uuid::Uuid;

pub(crate) const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS fanouts (
        uid TEXT PRIMARY KEY, workspace TEXT NOT NULL, base_cwd TEXT NOT NULL,
        base_rev TEXT NOT NULL, base_branch TEXT NOT NULL, task TEXT NOT NULL,
        checks TEXT NOT NULL, state TEXT NOT NULL, winner INTEGER, pull_request TEXT,
        created_ms INTEGER NOT NULL, updated_ms INTEGER NOT NULL
    ) STRICT;
    CREATE TABLE IF NOT EXISTS fanout_attempts (
        fanout_uid TEXT NOT NULL REFERENCES fanouts(uid), idx INTEGER NOT NULL,
        vendor TEXT NOT NULL, account TEXT, role TEXT, mode TEXT,
        thread TEXT, worktree TEXT, branch TEXT,
        state TEXT NOT NULL, reason TEXT NOT NULL,
        checks_state TEXT NOT NULL, checks_exit INTEGER, checks_ms INTEGER,
        started_ms INTEGER, finished_ms INTEGER, last_turn TEXT,
        PRIMARY KEY (fanout_uid, idx)
    ) STRICT;
";

/// A fan-out to record. Attempts are numbered from 1, in this order.
pub(crate) struct NewFanout {
    pub uid: Uuid,
    pub workspace: String,
    pub base_cwd: String,
    pub base_rev: String,
    pub base_branch: String,
    pub task: String,
    pub checks: Vec<String>,
    pub attempts: Vec<AttemptSpec>,
}

pub(crate) struct FanoutRow {
    pub fanout: Uuid,
    pub workspace: String,
    pub base_cwd: String,
    pub base_rev: String,
    pub base_branch: String,
    pub task: String,
    pub checks: Vec<String>,
    pub state: FanoutState,
    pub winner: Option<u8>,
    pub pull_request: Option<String>,
    pub created_ms: i64,
    pub attempts: Vec<AttemptRow>,
}

pub(crate) struct AttemptRow {
    pub index: u8,
    pub spec: AttemptSpec,
    pub thread: Option<Uuid>,
    pub worktree: Option<String>,
    pub branch: Option<String>,
    pub state: AttemptState,
    pub reason: String,
    pub checks: ChecksState,
    pub checks_exit: Option<i32>,
    pub checks_ms: Option<u64>,
    pub started_ms: Option<i64>,
    pub finished_ms: Option<i64>,
    /// The newest turn of its thread when it was last seen ending.
    pub last_turn: Option<Uuid>,
}

pub(crate) enum AttemptChange {
    Provisioned {
        thread: Uuid,
        worktree: String,
        branch: String,
    },
    State {
        state: AttemptState,
        reason: String,
        at_ms: i64,
    },
    Checks {
        state: ChecksState,
        exit: Option<i32>,
        duration_ms: Option<u64>,
    },
    /// The newest turn of its thread, recorded as it ends.
    LastTurn(Option<Uuid>),
}

/// The wire spelling of a unit enum, which is also how it is stored.
fn word<T: Serialize>(value: T) -> io::Result<String> {
    match serde_json::to_value(value)? {
        serde_json::Value::String(s) => Ok(s),
        other => Err(io::Error::other(format!("not a word: {other}"))),
    }
}

fn invalid(column: usize, e: impl std::error::Error + Send + Sync + 'static) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(column, Type::Text, Box::new(e))
}

fn unword<T: DeserializeOwned>(column: usize, s: String) -> rusqlite::Result<T> {
    serde_json::from_value(s.into()).map_err(|e| invalid(column, e))
}

fn uuid(column: usize, s: String) -> rusqlite::Result<Uuid> {
    s.parse().map_err(|e| invalid(column, e))
}

fn attempt(r: &Row) -> rusqlite::Result<AttemptRow> {
    Ok(AttemptRow {
        index: r.get("idx")?,
        spec: AttemptSpec {
            vendor: r.get("vendor")?,
            account: r.get("account")?,
            role: r.get("role")?,
            mode: r
                .get::<_, Option<String>>("mode")?
                .map(|s| unword(0, s))
                .transpose()?,
        },
        thread: r
            .get::<_, Option<String>>("thread")?
            .map(|s| uuid(0, s))
            .transpose()?,
        worktree: r.get("worktree")?,
        branch: r.get("branch")?,
        state: unword(0, r.get("state")?)?,
        reason: r.get("reason")?,
        checks: unword(0, r.get("checks_state")?)?,
        checks_exit: r.get("checks_exit")?,
        checks_ms: r.get("checks_ms")?,
        started_ms: r.get("started_ms")?,
        finished_ms: r.get("finished_ms")?,
        last_turn: r
            .get::<_, Option<String>>("last_turn")?
            .map(|s| uuid(0, s))
            .transpose()?,
    })
}

fn fanout(r: &Row) -> rusqlite::Result<FanoutRow> {
    let checks: String = r.get("checks")?;
    Ok(FanoutRow {
        fanout: uuid(0, r.get("uid")?)?,
        workspace: r.get("workspace")?,
        base_cwd: r.get("base_cwd")?,
        base_rev: r.get("base_rev")?,
        base_branch: r.get("base_branch")?,
        task: r.get("task")?,
        checks: serde_json::from_str(&checks).map_err(|e| invalid(0, e))?,
        state: unword(0, r.get("state")?)?,
        winner: r.get("winner")?,
        pull_request: r.get("pull_request")?,
        created_ms: r.get("created_ms")?,
        attempts: Vec::new(),
    })
}

fn found(changed: usize) -> io::Result<()> {
    if changed == 1 {
        Ok(())
    } else {
        Err(io::Error::new(io::ErrorKind::NotFound, "no such fan-out"))
    }
}

impl Store {
    /// `false` when the uid is already recorded; nothing is changed then.
    pub(crate) fn create_fanout(&self, new: &NewFanout) -> io::Result<bool> {
        let uid = new.uid.to_string();
        let tx = self.conn.unchecked_transaction().map_err(db_err)?;
        let inserted = tx
            .execute(
                "INSERT OR IGNORE INTO fanouts
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,NULL,NULL,?9,?9)",
                params![
                    uid,
                    new.workspace,
                    new.base_cwd,
                    new.base_rev,
                    new.base_branch,
                    new.task,
                    serde_json::to_string(&new.checks)?,
                    word(FanoutState::Running)?,
                    now_ms() as i64
                ],
            )
            .map_err(db_err)?;
        if inserted == 0 {
            return Ok(false);
        }
        for (index, spec) in (1_i64..).zip(&new.attempts) {
            tx.execute(
                "INSERT INTO fanout_attempts
                 (fanout_uid,idx,vendor,account,role,mode,state,reason,checks_state)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,'',?8)",
                params![
                    uid,
                    index,
                    spec.vendor,
                    spec.account,
                    spec.role,
                    spec.mode.map(word).transpose()?,
                    word(AttemptState::Starting)?,
                    word(ChecksState::None)?
                ],
            )
            .map_err(db_err)?;
        }
        tx.commit().map_err(db_err)?;
        Ok(true)
    }

    pub(crate) fn fanout(&self, uid: Uuid) -> io::Result<Option<FanoutRow>> {
        let row = self
            .conn
            .query_row(
                "SELECT * FROM fanouts WHERE uid=?1",
                [uid.to_string()],
                fanout,
            )
            .optional()
            .map_err(db_err)?;
        row.map(|row| self.with_attempts(row)).transpose()
    }

    /// Newest first.
    pub(crate) fn fanouts(&self, workspace: Option<&str>) -> io::Result<Vec<FanoutRow>> {
        self.select_fanouts("?1 IS NULL OR workspace=?1", params![workspace])
    }

    /// Those the controller still has to drive, newest first.
    pub(crate) fn active_fanouts(&self) -> io::Result<Vec<FanoutRow>> {
        self.select_fanouts(
            "state=?1 OR (state=?2 AND EXISTS (SELECT 1 FROM fanout_attempts
                WHERE fanout_uid=uid AND checks_state=?3))",
            params![
                word(FanoutState::Running)?,
                word(FanoutState::Done)?,
                word(ChecksState::Running)?
            ],
        )
    }

    fn select_fanouts(
        &self,
        filter: &str,
        values: &[&dyn rusqlite::ToSql],
    ) -> io::Result<Vec<FanoutRow>> {
        let sql =
            format!("SELECT * FROM fanouts WHERE {filter} ORDER BY created_ms DESC, uid DESC");
        let mut stmt = self.conn.prepare(&sql).map_err(db_err)?;
        stmt.query_map(values, fanout)
            .map_err(db_err)?
            .map(|row| self.with_attempts(row.map_err(db_err)?))
            .collect()
    }

    fn with_attempts(&self, mut row: FanoutRow) -> io::Result<FanoutRow> {
        let mut stmt = self
            .conn
            .prepare("SELECT * FROM fanout_attempts WHERE fanout_uid=?1 ORDER BY idx")
            .map_err(db_err)?;
        row.attempts = stmt
            .query_map([row.fanout.to_string()], attempt)
            .map_err(db_err)?
            .collect::<Result<_, _>>()
            .map_err(db_err)?;
        Ok(row)
    }

    /// `NotFound` when there is no such attempt.
    pub(crate) fn update_attempt(
        &self,
        uid: Uuid,
        index: u8,
        change: AttemptChange,
    ) -> io::Result<()> {
        let uid = uid.to_string();
        let tx = self.conn.unchecked_transaction().map_err(db_err)?;
        let changed = match change {
            AttemptChange::Provisioned {
                thread,
                worktree,
                branch,
            } => tx.execute(
                "UPDATE fanout_attempts SET thread=?3, worktree=?4, branch=?5
                 WHERE fanout_uid=?1 AND idx=?2",
                params![uid, index, thread.to_string(), worktree, branch],
            ),
            // The first start is kept. A new run reopens the end, and an end
            // reported again does not move it.
            AttemptChange::State {
                state,
                reason,
                at_ms,
            } => tx.execute(
                "UPDATE fanout_attempts SET state=?3, reason=?4,
                 started_ms=CASE WHEN ?3=?6 THEN coalesce(started_ms,?5) ELSE started_ms END,
                 finished_ms=CASE WHEN ?3 IN (?6,?7) THEN NULL
                     ELSE coalesce(finished_ms,?5) END
                 WHERE fanout_uid=?1 AND idx=?2",
                params![
                    uid,
                    index,
                    word(state)?,
                    reason,
                    at_ms,
                    word(AttemptState::Running)?,
                    word(AttemptState::Starting)?
                ],
            ),
            AttemptChange::Checks {
                state,
                exit,
                duration_ms,
            } => tx.execute(
                "UPDATE fanout_attempts SET checks_state=?3, checks_exit=?4, checks_ms=?5
                 WHERE fanout_uid=?1 AND idx=?2",
                params![uid, index, word(state)?, exit, duration_ms],
            ),
            AttemptChange::LastTurn(turn) => tx.execute(
                "UPDATE fanout_attempts SET last_turn=?3 WHERE fanout_uid=?1 AND idx=?2",
                params![uid, index, turn.map(|t| t.to_string())],
            ),
        }
        .map_err(db_err)?;
        found(changed)?;
        tx.execute(
            "UPDATE fanouts SET updated_ms=?2 WHERE uid=?1",
            params![uid, now_ms() as i64],
        )
        .map_err(db_err)?;
        tx.commit().map_err(db_err)
    }

    /// A done fan-out goes back to running, and only a done one: `false`
    /// when it is in another state by now.
    pub(crate) fn reopen_fanout(&self, uid: Uuid) -> io::Result<bool> {
        let changed = self
            .conn
            .execute(
                "UPDATE fanouts SET state=?2, updated_ms=?4 WHERE uid=?1 AND state=?3",
                params![
                    uid.to_string(),
                    word(FanoutState::Running)?,
                    word(FanoutState::Done)?,
                    now_ms() as i64
                ],
            )
            .map_err(db_err)?;
        Ok(changed == 1)
    }

    /// An ended attempt of a running fan-out goes back to running, with its
    /// checks and its end cleared. `false` when either is elsewhere by now.
    pub(crate) fn reopen_attempt(&self, uid: Uuid, index: u8) -> io::Result<bool> {
        let changed = self
            .conn
            .execute(
                "UPDATE fanout_attempts SET state=?3, reason='', checks_state=?7,
                 checks_exit=NULL, checks_ms=NULL, finished_ms=NULL
                 WHERE fanout_uid=?1 AND idx=?2 AND state IN (?4,?5,?6)
                 AND EXISTS (SELECT 1 FROM fanouts WHERE uid=?1 AND state=?3)",
                params![
                    uid.to_string(),
                    index,
                    word(AttemptState::Running)?,
                    word(AttemptState::Finished)?,
                    word(AttemptState::Failed)?,
                    word(AttemptState::Stopped)?,
                    word(ChecksState::None)?
                ],
            )
            .map_err(db_err)?;
        Ok(changed == 1)
    }

    /// Mark an ended attempt discarded, and its fan-out once all are. `false`
    /// when the fan-out is running again, or there is no such attempt.
    pub(crate) fn discard_attempt(&self, uid: Uuid, index: u8) -> io::Result<bool> {
        let (uid, discarded) = (uid.to_string(), word(AttemptState::Discarded)?);
        let tx = self.conn.unchecked_transaction().map_err(db_err)?;
        let changed = tx
            .execute(
                "UPDATE fanout_attempts SET state=?3 WHERE fanout_uid=?1 AND idx=?2
                 AND EXISTS (SELECT 1 FROM fanouts WHERE uid=?1 AND state<>?4)",
                params![uid, index, discarded, word(FanoutState::Running)?],
            )
            .map_err(db_err)?;
        if changed != 1 {
            return Ok(false);
        }
        // A picked fan-out stays picked: its pull request exists.
        tx.execute(
            "UPDATE fanouts SET updated_ms=?3, state=CASE WHEN state=?5 OR EXISTS
                 (SELECT 1 FROM fanout_attempts WHERE fanout_uid=?1 AND state<>?2)
             THEN state ELSE ?4 END WHERE uid=?1",
            params![
                uid,
                discarded,
                now_ms() as i64,
                word(FanoutState::Discarded)?,
                word(FanoutState::Picked)?
            ],
        )
        .map_err(db_err)?;
        tx.commit().map_err(db_err)?;
        Ok(true)
    }

    /// Record the winner and its pull request, only from done or cancelled.
    /// `true` also when it is already picked with the same ones, so a repeat
    /// is harmless; `false` in any other state.
    pub(crate) fn pick_fanout(&self, uid: Uuid, winner: u8, url: &str) -> io::Result<bool> {
        let changed = self
            .conn
            .execute(
                "UPDATE fanouts SET state=?2, winner=?3, pull_request=?4, updated_ms=?7
                 WHERE uid=?1 AND (state IN (?5,?6)
                   OR (state=?2 AND winner=?3 AND pull_request=?4))",
                params![
                    uid.to_string(),
                    word(FanoutState::Picked)?,
                    winner,
                    url,
                    word(FanoutState::Done)?,
                    word(FanoutState::Cancelled)?,
                    now_ms() as i64
                ],
            )
            .map_err(db_err)?;
        Ok(changed == 1)
    }

    /// A `None` winner or pull request keeps what is recorded.
    pub(crate) fn set_fanout(
        &self,
        uid: Uuid,
        state: FanoutState,
        winner: Option<u8>,
        pull_request: Option<&str>,
    ) -> io::Result<()> {
        let changed = self
            .conn
            .execute(
                "UPDATE fanouts SET state=?2, winner=coalesce(?3,winner),
                 pull_request=coalesce(?4,pull_request), updated_ms=?5 WHERE uid=?1",
                params![
                    uid.to_string(),
                    word(state)?,
                    winner,
                    pull_request,
                    now_ms() as i64
                ],
            )
            .map_err(db_err)?;
        found(changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use poimen_protocol::v2::threads::PermissionMode;
    use std::os::unix::fs::DirBuilderExt;

    fn store() -> Store {
        let dir = std::env::temp_dir().join(format!("fanouts-628-{}", Uuid::now_v7()));
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        Store::open(&dir).unwrap()
    }

    fn new(uid: u128, workspace: &str) -> NewFanout {
        NewFanout {
            uid: Uuid::from_u128(uid),
            workspace: workspace.into(),
            base_cwd: "/repo".into(),
            base_rev: "a".repeat(40),
            base_branch: "main".into(),
            task: "add retry".into(),
            checks: vec!["cargo".into(), "test".into()],
            attempts: vec![
                AttemptSpec {
                    vendor: "claude".into(),
                    account: None,
                    role: None,
                    mode: None,
                },
                AttemptSpec {
                    vendor: "codex".into(),
                    account: Some("work".into()),
                    role: Some("reviewer".into()),
                    mode: Some(PermissionMode::Edit),
                },
            ],
        }
    }

    #[test]
    fn fanouts_reopen_only_from_done_and_ended() {
        let db = store();
        let uid = Uuid::from_u128(9);
        db.create_fanout(&new(9, "w1")).unwrap();
        // Running, starting: neither goes anywhere.
        assert!(!db.reopen_fanout(uid).unwrap());
        assert!(!db.reopen_attempt(uid, 1).unwrap());
        let ended = AttemptChange::State {
            state: AttemptState::Finished,
            reason: "done".into(),
            at_ms: 5,
        };
        db.update_attempt(uid, 1, ended).unwrap();
        let turn = Some(Uuid::from_u128(3));
        db.update_attempt(uid, 1, AttemptChange::LastTurn(turn))
            .unwrap();
        let passed = AttemptChange::Checks {
            state: ChecksState::Passed,
            exit: Some(0),
            duration_ms: Some(1),
        };
        db.update_attempt(uid, 1, passed).unwrap();
        for state in [
            FanoutState::Picked,
            FanoutState::Cancelled,
            FanoutState::Discarded,
        ] {
            db.set_fanout(uid, state, None, None).unwrap();
            assert!(!db.reopen_fanout(uid).unwrap());
            assert!(!db.reopen_attempt(uid, 1).unwrap());
        }
        db.set_fanout(uid, FanoutState::Done, None, None).unwrap();
        assert!(db.reopen_fanout(uid).unwrap());
        assert!(!db.reopen_fanout(uid).unwrap());
        assert!(db.reopen_attempt(uid, 1).unwrap());
        let a = &db.fanout(uid).unwrap().unwrap().attempts[0];
        assert_eq!((a.state, a.reason.as_str()), (AttemptState::Running, ""));
        assert_eq!(
            (a.checks, a.checks_exit, a.checks_ms),
            (ChecksState::None, None, None)
        );
        assert_eq!((a.finished_ms, a.last_turn), (None, turn));
    }

    #[test]
    fn fanouts_are_picked_once_and_only_when_ended() {
        let db = store();
        let uid = Uuid::from_u128(11);
        db.create_fanout(&new(11, "w1")).unwrap();
        let url = "https://github.com/o/r/pull/1";
        assert!(!db.pick_fanout(uid, 1, url).unwrap(), "running");
        db.set_fanout(uid, FanoutState::Done, None, None).unwrap();
        assert!(db.pick_fanout(uid, 1, url).unwrap());
        // The same pick again is fine, another winner or pull request is not.
        assert!(db.pick_fanout(uid, 1, url).unwrap());
        assert!(!db.pick_fanout(uid, 2, url).unwrap());
        assert!(
            !db.pick_fanout(uid, 1, "https://github.com/o/r/pull/2")
                .unwrap()
        );
        let row = db.fanout(uid).unwrap().unwrap();
        assert_eq!(row.state, FanoutState::Picked);
        assert_eq!(
            (row.winner, row.pull_request.as_deref()),
            (Some(1), Some(url))
        );
        let other = Uuid::from_u128(12);
        db.create_fanout(&new(12, "w1")).unwrap();
        db.set_fanout(other, FanoutState::Cancelled, None, None)
            .unwrap();
        assert!(db.pick_fanout(other, 2, url).unwrap());
        db.set_fanout(other, FanoutState::Discarded, None, None)
            .unwrap();
        assert!(!db.pick_fanout(other, 2, url).unwrap());
    }

    #[test]
    fn fanouts_are_discarded_with_their_last_attempt() {
        let db = store();
        let uid = Uuid::from_u128(13);
        db.create_fanout(&new(13, "w1")).unwrap();
        // Still running: nothing moves.
        assert!(!db.discard_attempt(uid, 1).unwrap());
        db.set_fanout(uid, FanoutState::Done, None, None).unwrap();
        assert!(!db.discard_attempt(uid, 3).unwrap());
        assert!(db.discard_attempt(uid, 1).unwrap());
        assert_eq!(db.fanout(uid).unwrap().unwrap().state, FanoutState::Done);
        assert!(db.discard_attempt(uid, 2).unwrap());
        let row = db.fanout(uid).unwrap().unwrap();
        assert_eq!(row.state, FanoutState::Discarded);
        assert_eq!(row.attempts[1].state, AttemptState::Discarded);

        // A picked one keeps its pull request, whatever is discarded.
        let picked = Uuid::from_u128(14);
        db.create_fanout(&new(14, "w1")).unwrap();
        db.set_fanout(picked, FanoutState::Done, None, None)
            .unwrap();
        let url = "https://github.com/o/r/pull/1";
        assert!(db.pick_fanout(picked, 1, url).unwrap());
        assert!(db.discard_attempt(picked, 1).unwrap());
        assert!(db.discard_attempt(picked, 2).unwrap());
        let row = db.fanout(picked).unwrap().unwrap();
        assert_eq!(row.state, FanoutState::Picked);
        assert!(db.pick_fanout(picked, 1, url).unwrap());
    }

    #[test]
    fn a_fanout_is_stored_once() {
        let db = store();
        let first = new(1, "w1");
        assert!(db.create_fanout(&first).unwrap());
        let mut again = new(1, "w1");
        again.task = "something else".into();
        assert!(!db.create_fanout(&again).unwrap());

        let row = db.fanout(first.uid).unwrap().unwrap();
        assert_eq!(row.fanout, first.uid);
        assert_eq!(row.workspace, "w1");
        assert_eq!(row.base_cwd, "/repo");
        assert_eq!(row.base_rev, first.base_rev);
        assert_eq!(row.base_branch, "main");
        assert_eq!(row.task, "add retry");
        assert_eq!(row.checks, first.checks);
        assert_eq!(row.state, FanoutState::Running);
        assert_eq!((row.winner, row.pull_request), (None, None));
        assert!(row.created_ms > 0);
        assert_eq!(row.attempts.len(), 2);
        for (i, (attempt, spec)) in row.attempts.iter().zip(&first.attempts).enumerate() {
            assert_eq!(usize::from(attempt.index), i + 1);
            assert_eq!(&attempt.spec, spec);
            assert_eq!(attempt.state, AttemptState::Starting);
            assert_eq!(attempt.checks, ChecksState::None);
            assert_eq!(attempt.thread, None);
        }
        assert!(db.fanout(Uuid::from_u128(9)).unwrap().is_none());

        assert!(db.create_fanout(&new(2, "w2")).unwrap());
        let ids = |workspace| -> Vec<u128> {
            let rows = db.fanouts(workspace).unwrap();
            rows.iter().map(|r| r.fanout.as_u128()).collect()
        };
        assert_eq!(ids(None), [2, 1]);
        assert_eq!(ids(Some("w1")), [1]);
    }

    #[test]
    fn attempt_changes_are_kept() {
        let db = store();
        let uid = Uuid::from_u128(1);
        db.create_fanout(&new(1, "w1")).unwrap();
        let thread = Uuid::from_u128(7);
        let state = |state, reason: &str, at_ms| AttemptChange::State {
            state,
            reason: reason.into(),
            at_ms,
        };
        let change = |c| db.update_attempt(uid, 2, c).unwrap();
        let read = || db.fanout(uid).unwrap().unwrap().attempts.remove(1);

        change(AttemptChange::Provisioned {
            thread,
            worktree: "/w".into(),
            branch: "fanout-1-2".into(),
        });
        change(state(AttemptState::Running, "", 10));
        change(state(AttemptState::Finished, "ended", 20));
        change(AttemptChange::Checks {
            state: ChecksState::Passed,
            exit: Some(0),
            duration_ms: Some(1500),
        });
        let a = read();
        assert_eq!(a.thread, Some(thread));
        assert_eq!(a.worktree.as_deref(), Some("/w"));
        assert_eq!(a.branch.as_deref(), Some("fanout-1-2"));
        assert_eq!(
            (a.state, a.reason.as_str()),
            (AttemptState::Finished, "ended")
        );
        assert_eq!((a.checks, a.checks_exit), (ChecksState::Passed, Some(0)));
        assert_eq!(a.checks_ms, Some(1500));
        assert_eq!((a.started_ms, a.finished_ms), (Some(10), Some(20)));

        // Continued in `:chat`: the first start stays, the end is open again.
        change(state(AttemptState::Running, "", 30));
        assert_eq!((read().started_ms, read().finished_ms), (Some(10), None));
        change(state(AttemptState::Stopped, "interrupted", 40));
        // Reporting the same end twice does not move it.
        change(state(AttemptState::Stopped, "interrupted", 50));
        assert_eq!(read().finished_ms, Some(40));

        let other = db.fanout(uid).unwrap().unwrap().attempts.remove(0);
        assert_eq!(other.state, AttemptState::Starting);
        let missing = db.update_attempt(uid, 3, state(AttemptState::Failed, "", 1));
        assert_eq!(missing.unwrap_err().kind(), io::ErrorKind::NotFound);

        let url = "https://github.com/o/r/pull/1";
        db.set_fanout(uid, FanoutState::Picked, Some(2), Some(url))
            .unwrap();
        // A later state change keeps what was published.
        db.set_fanout(uid, FanoutState::Discarded, None, None)
            .unwrap();
        let row = db.fanout(uid).unwrap().unwrap();
        assert_eq!(row.state, FanoutState::Discarded);
        assert_eq!(row.winner, Some(2));
        assert_eq!(row.pull_request.as_deref(), Some(url));
        let missing = db.set_fanout(Uuid::from_u128(9), FanoutState::Done, None, None);
        assert_eq!(missing.unwrap_err().kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn active_lists_only_unfinished() {
        let db = store();
        for (uid, state) in [
            (1, FanoutState::Running),
            (2, FanoutState::Done),
            (3, FanoutState::Done),
            (4, FanoutState::Picked),
            (5, FanoutState::Cancelled),
            (6, FanoutState::Discarded),
        ] {
            db.create_fanout(&new(uid, "w1")).unwrap();
            db.set_fanout(Uuid::from_u128(uid), state, None, None)
                .unwrap();
        }
        // Checks left `running` only matter while the fan-out is `done`.
        for uid in [3, 5] {
            db.update_attempt(
                Uuid::from_u128(uid),
                1,
                AttemptChange::Checks {
                    state: ChecksState::Running,
                    exit: None,
                    duration_ms: None,
                },
            )
            .unwrap();
        }
        let active = db.active_fanouts().unwrap();
        let ids: Vec<u128> = active.iter().map(|r| r.fanout.as_u128()).collect();
        assert_eq!(ids, [3, 1]);
    }
}
