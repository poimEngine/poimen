//! Durable row events and reconstruction of the local SQLite projection.
//! A Watch window can expire without removing the events needed by recovery.
use super::Store;
use rusqlite::{Connection, TransactionBehavior, config::DbConfig, params};

const TABLES: &[&str] = &[
    "create_requests",
    "create_digests",
    "session_attempts",
    "labels",
    "agent_messages",
    "agent_waits",
    "agent_policies",
    "agent_deliveries",
    "agent_evidence",
    "agents",
    "access_grants",
    "resources",
    "node_fences",
    "assignment_claims",
    "result_receipts",
    "remote_outbox",
    "remote_inbox",
    "schedules",
    "schedule_occurrences",
    "bus_topics",
    "bus_partition_messages",
    "bus_group_leases",
    "bus_group_members",
    "backlog_tasks",
    "event_pattern_runs",
    "flow_topic_retention",
    "event_pattern_agents",
    "autonomy_decisions",
    "managed_patterns",
    "pattern_outputs",
    "pattern_questions",
    "retired_resources",
    "stream_head",
    "changes",
    "effects",
    "outbox",
];

struct Table {
    name: &'static str,
    columns: Vec<String>,
    key: Vec<String>,
}

impl Table {
    fn load(db: &Connection, name: &'static str) -> rusqlite::Result<Option<Self>> {
        // table_info excludes generated columns. Never interpolate data from the event log.
        let mut stmt = db.prepare("SELECT name,pk FROM pragma_table_info(?1) ORDER BY cid")?;
        let mut rows = stmt.query([name])?;
        let mut columns = vec![];
        let mut key = vec![];
        while let Some(row) = rows.next()? {
            let column: String = row.get(0)?;
            if !column
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_')
            {
                return Err(rusqlite::Error::InvalidColumnName(column));
            }
            if row.get::<_, i64>(1)? > 0 {
                key.push(column.clone());
            }
            columns.push(column);
        }
        Ok((!columns.is_empty()).then_some(Self { name, columns, key }))
    }

    fn values(&self, prefix: &str) -> String {
        let key = self
            .key
            .iter()
            .map(|k| format!("{prefix}\"{k}\""))
            .collect::<Vec<_>>()
            .join(",");
        let body = self
            .columns
            .iter()
            .map(|c| format!("'{c}',{prefix}\"{c}\""))
            .collect::<Vec<_>>()
            .join(",");
        format!("json_array({key}),json_object({body})")
    }

    fn track(&self, db: &Connection) -> rusqlite::Result<()> {
        let name = self.name;
        let installed: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='trigger' AND name=?1)",
            [format!("log_{name}_insert")],
            |r| r.get(0),
        )?;
        if installed {
            return Ok(());
        }
        // Seed the existing v1 rows once. Each trigger participates in its caller's transaction.
        db.execute_batch(&format!(
            "INSERT INTO event_log(entity,op,row_key,body) SELECT '{name}','put',{} FROM {name};",
            self.values(""),
        ))?;
        for (verb, op, prefix) in [
            ("insert", "put", "NEW."),
            ("update", "put", "NEW."),
            ("delete", "remove", "OLD."),
        ] {
            db.execute_batch(&format!(
                "CREATE TRIGGER log_{name}_{verb} AFTER {verb} ON {name} BEGIN
                   INSERT INTO event_log(entity,op,row_key,body) SELECT '{name}','{op}',{};
                 END;",
                self.values(prefix)
            ))?;
        }
        Ok(())
    }

    fn clear(&self, db: &Connection) -> rusqlite::Result<()> {
        db.execute(&format!("DELETE FROM {}", self.name), [])?;
        Ok(())
    }

    fn restore(&self, db: &Connection) -> rusqlite::Result<()> {
        let name = self.name;
        let values = self
            .columns
            .iter()
            .map(|c| format!("json_extract(e.body,'$.{c}')"))
            .collect::<Vec<_>>()
            .join(",");
        db.execute(
            &format!(
                "INSERT INTO {name} ({}) SELECT {values} FROM event_log e
             WHERE e.entity=?1 AND e.op='put' AND NOT EXISTS (
               SELECT 1 FROM event_log newer WHERE newer.entity=e.entity
               AND newer.row_key=e.row_key AND newer.position>e.position)",
                self.columns.join(",")
            ),
            [name],
        )?;
        if matches!(name, "agent_messages" | "agent_waits" | "access_grants") {
            // A deleted row still consumes its ID.
            db.execute("DELETE FROM sqlite_sequence WHERE name=?1", [name])?;
            db.execute("INSERT INTO sqlite_sequence(name,seq)
                SELECT ?1,coalesce(max(json_extract(body,'$.id')),0) FROM event_log WHERE entity=?1", [name])?;
        }
        Ok(())
    }
}

// A send may already be part of a larger delivery transaction. Savepoints
// nest, and rolling back only our own work keeps the caller's transaction open.
pub(super) fn atomic<T>(
    conn: &Connection,
    op: impl FnOnce() -> rusqlite::Result<T>,
) -> rusqlite::Result<T> {
    conn.execute_batch("SAVEPOINT journal_write;")?;
    let result = op().and_then(|value| {
        conn.execute_batch("RELEASE journal_write;")?;
        Ok(value)
    });
    if result.is_err() && !conn.is_autocommit() {
        conn.execute_batch("ROLLBACK TO journal_write; RELEASE journal_write;")?;
    }
    result
}

/// Keep the latest live version of each message and two high-water marks.
/// A deleted message still consumes its ID. The highest log position must
/// never be reused, even if it is a legacy queue event. Durable resource
/// transitions, Watch, effect receipts and pending deliveries stay intact.
pub(super) fn compact(conn: &Connection) -> rusqlite::Result<usize> {
    atomic(conn, || {
        // Restrict the exception to the one private writer. Other connections
        // always see the append-only guards, including during maintenance.
        let flag = DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER;
        let enabled = conn.db_config(flag)?;
        conn.set_db_config(flag, false)?;
        let result = conn.execute(
            "DELETE FROM event_log
             WHERE entity IN ('agent_messages','capacity_queue')
               AND position <> (SELECT max(position) FROM event_log)
               AND position <> coalesce((SELECT position FROM event_log WHERE entity='agent_messages'
                      ORDER BY json_extract(body,'$.id') DESC, position DESC LIMIT 1), -1)
               AND (entity='capacity_queue' OR op='remove' OR position NOT IN (
                     SELECT max(position) FROM event_log WHERE entity='agent_messages' GROUP BY row_key
               ))", []);
        conn.set_db_config(flag, enabled)?;
        result
    })
}

pub(super) trait Journal {
    fn install_journal(&self) -> rusqlite::Result<()>;
}

impl Journal for Connection {
    fn install_journal(&self) -> rusqlite::Result<()> {
        atomic(self, || {
            self.execute_batch(include_str!("journal.sql"))?;
            // These short-lived tickets survive a normal daemon restart in
            // their own table. Restoring a journal must never revive a caller.
            self.execute_batch(
                "DROP TRIGGER IF EXISTS log_capacity_queue_insert;
                 DROP TRIGGER IF EXISTS log_capacity_queue_update;
                 DROP TRIGGER IF EXISTS log_capacity_queue_delete;
                 INSERT OR IGNORE INTO stream_head
                 SELECT DISTINCT owner_machine,lower(hex(randomblob(16))),0,0 FROM resources
                 WHERE owner_machine NOT IN (SELECT origin FROM stream_head) GROUP BY owner_machine;",
            )?;
            for name in TABLES {
                if let Some(table) = Table::load(self, name)? {
                    table.track(self)?;
                }
            }
            compact(self)?;
            Ok(())
        })
    }
}

impl Store {
    /// Reconstruct derived data from this database's retained journal. No runtime callbacks.
    pub fn rebuild_projection(&mut self) -> rusqlite::Result<()> {
        self.replay(None)
    }

    /// Copy only committed events from a trusted local store into an empty recovery store.
    pub fn restore_journal(&mut self, source: &Store) -> rusqlite::Result<()> {
        self.replay(Some(&source.conn))
    }

    fn replay(&mut self, source: Option<&Connection>) -> rusqlite::Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(source) = source {
            if tx.query_row("SELECT EXISTS(SELECT 1 FROM event_log)", [], |r| {
                r.get::<_, bool>(0)
            })? {
                return Err(rusqlite::Error::InvalidQuery);
            }
            let mut query = source.prepare(
                "SELECT position,entity,row_key,op,body FROM event_log ORDER BY position",
            )?;
            let mut rows = query.query([])?;
            let mut append = tx.prepare("INSERT INTO event_log VALUES(?1,?2,?3,?4,?5)")?;
            while let Some(row) = rows.next()? {
                append.execute(params![
                    row.get::<_, rusqlite::types::Value>(0)?,
                    row.get::<_, rusqlite::types::Value>(1)?,
                    row.get::<_, rusqlite::types::Value>(2)?,
                    row.get::<_, rusqlite::types::Value>(3)?,
                    row.get::<_, rusqlite::types::Value>(4)?
                ])?;
            }
        }
        let count: i64 = tx.query_row("SELECT count(*) FROM event_log", [], |r| r.get(0))?;
        // Older databases may retain a queue event as their last position.
        let mut covered: i64 = tx.query_row(
            "SELECT count(*) FROM event_log WHERE entity='capacity_queue'",
            [],
            |r| r.get(0),
        )?;
        // Suppress recursive log entries, resource lifecycle triggers and Watch notifications
        // only on this private writer while materializing final rows.
        let flag = DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER;
        tx.set_db_config(flag, false)?;
        let result = (|| {
            let mut tables = Vec::with_capacity(TABLES.len());
            for name in TABLES {
                if let Some(table) = Table::load(&tx, name)? {
                    covered += tx.query_row(
                        "SELECT count(*) FROM event_log WHERE entity=?1",
                        [name],
                        |r| r.get::<_, i64>(0),
                    )?;
                    tables.push(table);
                }
            }
            // Clear children before parents so foreign_keys=ON never rejects rebuilds.
            for table in tables.iter().rev() {
                table.clear(&tx)?;
            }
            for table in &tables {
                table.restore(&tx)?;
            }
            let fk_violation: bool = tx.prepare("PRAGMA foreign_key_check")?.exists([])?;
            if fk_violation || covered != count {
                return Err(rusqlite::Error::InvalidQuery);
            }
            Ok(())
        })();
        tx.set_db_config(flag, true)?;
        result?;
        // Never allow an older cursor to resume into a restored timeline.
        tx.execute(
            "UPDATE stream_head SET incarnation=lower(hex(randomblob(16))),floor=seq",
            [],
        )?;
        tx.commit()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use poimen_domain::bus::MessageKind;
    use poimen_domain::topology::{PaneId, WorkspaceId};

    fn store() -> Store {
        let conn = Connection::open_in_memory().unwrap();
        Store::initialize(&conn).unwrap();
        Store {
            conn,
            mailbox_writes: Default::default(),
            _writer: std::fs::File::open(".").unwrap(),
        }
    }

    fn send(store: &Store, n: usize) {
        let ws: WorkspaceId = "w1".parse().unwrap();
        let pane: PaneId = "w1:p1".parse().unwrap();
        for i in 0..n {
            store
                .send_message(ws, pane, None, MessageKind::Update, &format!("message {i}"))
                .unwrap();
        }
    }

    fn snapshot(store: &Store) -> (Vec<(i64, String)>, i64) {
        let mut stmt = store
            .conn
            .prepare("SELECT id,payload FROM agent_messages ORDER BY id")
            .unwrap();
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let seq = store
            .conn
            .query_row(
                "SELECT seq FROM sqlite_sequence WHERE name='agent_messages'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        (rows, seq)
    }

    fn events(store: &Store) -> i64 {
        store
            .conn
            .query_row("SELECT count(*) FROM event_log", [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn compaction_bounds_the_log_and_replay_gives_the_same_state() {
        let mut store = store();
        send(&store, 3_500);
        let before = snapshot(&store);
        // Periodic compaction already ran at 1000, 2000 and 3000 messages.
        let live = before.0.len() as i64;
        // Without compaction the log would hold 3 500 puts and 1 500 removes.
        assert!(events(&store) < 3_400, "{} events", events(&store));
        compact(&store.conn).unwrap();
        assert!(events(&store) <= live + 2, "{} events", events(&store));
        store.rebuild_projection().unwrap();
        assert_eq!(snapshot(&store), before);
    }

    #[test]
    fn a_deleted_newest_row_still_consumes_its_id_after_compaction() {
        let mut store = store();
        send(&store, 5);
        store
            .conn
            .execute("DELETE FROM agent_messages WHERE id=5", [])
            .unwrap();
        compact(&store.conn).unwrap();
        store.rebuild_projection().unwrap();
        send(&store, 1);
        assert_eq!(snapshot(&store).0.last().unwrap().0, 6);
    }

    #[test]
    fn positions_never_repeat_and_the_log_stays_append_only() {
        let store = store();
        send(&store, 20);
        let max = |s: &Store| -> i64 {
            s.conn
                .query_row("SELECT max(position) FROM event_log", [], |r| r.get(0))
                .unwrap()
        };
        let top = max(&store);
        compact(&store.conn).unwrap();
        assert_eq!(max(&store), top);
        send(&store, 1);
        assert!(max(&store) > top);
        assert!(store.conn.execute("DELETE FROM event_log", []).is_err());
        assert!(
            store
                .conn
                .execute("UPDATE event_log SET op='put'", [])
                .is_err()
        );
    }

    #[test]
    fn install_failure_rolls_back_ddl_and_preserves_outer_transaction() {
        let conn = Connection::open_in_memory().unwrap();
        // An incompatible pre-existing table makes installation fail midway.
        conn.execute_batch("BEGIN; CREATE TABLE resources(uid TEXT);")
            .unwrap();
        assert!(conn.install_journal().is_err());
        assert!(!conn.is_autocommit());
        assert!(conn.prepare("SELECT position FROM event_log").is_err());
        conn.execute_batch("INSERT INTO resources VALUES('kept'); COMMIT;")
            .unwrap();
        assert_eq!(
            conn.query_row("SELECT uid FROM resources", [], |r| r.get::<_, String>(0))
                .unwrap(),
            "kept"
        );
    }

    #[test]
    fn old_queue_triggers_are_retired_without_reviving_or_losing_live_tickets() {
        let source = store();
        let db = &source.conn;
        Table::load(db, "capacity_queue")
            .unwrap()
            .unwrap()
            .track(db)
            .unwrap();
        let first = uuid::Uuid::now_v7();
        let enqueue = |id| source.enqueue(id, None, &"a".repeat(64), 750).unwrap();
        assert!(enqueue(first));
        db.install_journal().unwrap();
        assert_eq!(events(&source), 1); // retained log position, not a restorable ticket
        assert!(enqueue(uuid::Uuid::now_v7()));
        assert_eq!(events(&source), 1);
        let mut copy = store();
        copy.restore_journal(&source).unwrap();
        let queued = |s: &Store| {
            s.conn
                .query_row("SELECT count(*) FROM capacity_queue", [], |r| {
                    r.get::<_, i64>(0)
                })
                .unwrap()
        };
        assert_eq!(queued(&source), 2);
        assert_eq!(queued(&copy), 0);
        send(&source, 1);
        compact(db).unwrap();
        assert_eq!(events(&source), 1);
    }

    #[test]
    fn a_failed_prune_cannot_commit_a_message_or_its_log_entry() {
        let store = store();
        send(&store, 2_000);
        let before = snapshot(&store);
        let count = events(&store);
        store
            .conn
            .execute_batch(
                "CREATE TRIGGER stop_prune BEFORE DELETE ON agent_messages
            BEGIN SELECT RAISE(FAIL,'prune failed'); END;",
            )
            .unwrap();
        assert!(
            store
                .send_message(
                    "w1".parse().unwrap(),
                    "w1:p1".parse().unwrap(),
                    None,
                    MessageKind::Update,
                    "undelivered"
                )
                .is_err()
        );
        assert_eq!(snapshot(&store), before);
        assert_eq!(events(&store), count);
        assert!(store.conn.is_autocommit());
    }

    #[test]
    fn acknowledgements_and_workspace_boundaries_survive_restore() {
        let original = store();
        let pane = "w2:p1".parse().unwrap();
        original
            .send_message(
                "w2".parse().unwrap(),
                pane,
                None,
                MessageKind::Brief,
                "keep",
            )
            .unwrap();
        send(&original, 2001);
        original
            .ack_message(poimen_domain::bus::MessageId::new(1), pane)
            .unwrap();
        compact(&original.conn).unwrap();
        let mut copy = store();
        copy.restore_journal(&original).unwrap();
        assert_eq!(snapshot(&copy), snapshot(&original));
        let kept = copy
            .read_messages("w2".parse().unwrap(), pane, false, None)
            .unwrap();
        assert_eq!(kept.len(), 1);
        assert!(kept[0].acked);
        assert_eq!(kept[0].payload, "keep");
        assert_eq!(events(&copy), 2001);
    }

    #[test]
    fn other_tables_keep_their_full_history() {
        let store = store();
        store
            .conn
            .execute(
                "INSERT INTO labels(target,scope,label) VALUES('w1','ws','a')",
                [],
            )
            .unwrap();
        store
            .conn
            .execute("UPDATE labels SET label='b' WHERE target='w1'", [])
            .unwrap();
        let count = |s: &Store| -> i64 {
            s.conn
                .query_row(
                    "SELECT count(*) FROM event_log WHERE entity='labels'",
                    [],
                    |r| r.get(0),
                )
                .unwrap()
        };
        let before = count(&store);
        compact(&store.conn).unwrap();
        assert_eq!(count(&store), before);
    }

    #[test]
    fn rebuild_and_restore_preserve_policies_deliveries_and_evidence_with_foreign_keys() {
        let mut original = store();
        original
            .conn
            .execute(
                "INSERT INTO agent_policies(pane,session,attempt,root,depth,cwd,policy)
                 VALUES('w1:p1','s1','att-1','root-1',0,'/tmp','{\"name\":\"a\"}')",
                [],
            )
            .unwrap();
        original
            .conn
            .execute(
                "INSERT INTO agent_waits(workspace,waiter_pane,awaited_panes_json,reason,status,created_at_ms)
                 VALUES('w1','w1:p2','[\"w1:p1\"]','keyed','pending',100)",
                [],
            )
            .unwrap();
        let wait_id = original.conn.last_insert_rowid();
        original
            .conn
            .execute(
                "INSERT INTO agent_deliveries(producer,recipient,result_key,wait_id,message_id,payload)
                 VALUES('w1:p1','w1:p2','k1',?1,'m1','{\"ok\":true}')",
                [wait_id],
            )
            .unwrap();
        original
            .conn
            .execute(
                "INSERT INTO agent_evidence(producer,recipient,result_key,attempt_uid,input_revision,format,sha256,accepted_at_ms)
                 VALUES('w1:p1','w1:p2','k1','att-1','rev1','json','abc',200)",
                [],
            )
            .unwrap();

        original.rebuild_projection().unwrap();
        let mut copy = store();
        copy.restore_journal(&original).unwrap();

        for db in [&original.conn, &copy.conn] {
            let policies: i64 = db
                .query_row(
                    "SELECT count(*) FROM agent_policies WHERE pane='w1:p1'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let deliveries: i64 = db
                .query_row(
                    "SELECT count(*) FROM agent_deliveries WHERE result_key='k1' AND wait_id=?1",
                    [wait_id],
                    |r| r.get(0),
                )
                .unwrap();
            let evidence: i64 = db
                .query_row(
                    "SELECT count(*) FROM agent_evidence WHERE result_key='k1' AND sha256='abc'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!((policies, deliveries, evidence), (1, 1, 1));
        }
    }
}
