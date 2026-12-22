//! Append-only row events and reconstruction of the local SQLite projection.
//! A Watch window can expire without removing the events needed by recovery.
use super::Store;
use rusqlite::{Connection, TransactionBehavior, config::DbConfig, params};

const TABLES: &[&str] = &[
    "create_requests",
    "agent_messages",
    "agent_waits",
    "agents",
    "access_grants",
    "resources",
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

    fn restore(&self, db: &Connection) -> rusqlite::Result<()> {
        let name = self.name;
        let values = self
            .columns
            .iter()
            .map(|c| format!("json_extract(e.body,'$.{c}')"))
            .collect::<Vec<_>>()
            .join(",");
        db.execute(&format!("DELETE FROM {name}"), [])?;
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

pub(super) trait Journal {
    fn install_journal(&self) -> rusqlite::Result<()>;
}

impl Journal for Connection {
    fn install_journal(&self) -> rusqlite::Result<()> {
        self.execute_batch("SAVEPOINT journal_install;")?;
        // Some pre-v1 installations still lack the optional agent fields when
        // the journal is first installed. Include them in the capture triggers.
        for col in ["role", "model", "worktree_path"] {
            let present: bool = self.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('agents') WHERE name=?1)",
                [col],
                |r| r.get(0),
            )?;
            if !present {
                self.execute(&format!("ALTER TABLE agents ADD COLUMN {col} TEXT"), [])?;
            }
        }
        self.execute_batch(include_str!("journal.sql"))?;
        self.execute_batch(
            "INSERT OR IGNORE INTO stream_head
             SELECT DISTINCT owner_machine,lower(hex(randomblob(16))),0,0 FROM resources
             WHERE owner_machine NOT IN (SELECT origin FROM stream_head) GROUP BY owner_machine;",
        )?;
        for name in TABLES {
            if let Some(table) = Table::load(self, name)? {
                table.track(self)?;
            }
        }
        self.execute_batch("RELEASE journal_install;")
    }
}

impl Store {
    /// Reconstruct derived data from this database's immutable journal. No runtime callbacks.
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
        let mut covered = 0i64;
        // Suppress recursive log entries, resource lifecycle triggers and Watch notifications
        // only on this private writer while materializing final rows.
        let flag = DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER;
        tx.set_db_config(flag, false)?;
        let result = (|| {
            for name in TABLES {
                if let Some(table) = Table::load(&tx, name)? {
                    covered += tx.query_row(
                        "SELECT count(*) FROM event_log WHERE entity=?1",
                        [name],
                        |r| r.get::<_, i64>(0),
                    )?;
                    table.restore(&tx)?;
                }
            }
            if covered != count {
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
