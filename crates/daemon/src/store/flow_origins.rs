use super::{Store, db_err};
use rusqlite::{OptionalExtension, params};
use std::io;
use uuid::Uuid;

pub(crate) struct FlowOrigin<'a> {
    pub principal: &'a str,
    pub request: Uuid,
    pub scope: &'a str,
    pub pattern: Uuid,
    pub revision: Uuid,
    pub input_revision: &'a str,
    pub fingerprint: String,
    pub deadline: u64,
}

impl Store {
    pub(crate) fn flow_origin_ids(&self, run: Uuid) -> io::Result<Option<serde_json::Value>> {
        self.conn.query_row("SELECT pattern_id,revision,input_revision FROM flow_run_origins WHERE run_uid=?",[run.to_string()],|r| {
            Ok(serde_json::json!({"pattern_id":r.get::<_,String>(0)?,"revision":r.get::<_,String>(1)?,"input_revision":r.get::<_,String>(2)?}))
        }).optional().map_err(db_err)
    }

    pub(crate) fn flow_start_receipt(
        &self,
        origin: &FlowOrigin<'_>,
    ) -> io::Result<Option<(Uuid, u64)>> {
        let row: Option<(String,u64,String)> = self.conn.query_row(
            "SELECT run_uid,receipt,fingerprint FROM flow_run_origins WHERE principal=? AND request_id=?",
            params![origin.principal,origin.request.to_string()], |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional().map_err(db_err)?;
        row.map(|(uid, version, hash)| {
            if hash != origin.fingerprint {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "request ID belongs to a different launch",
                ));
            }
            Ok((uid.parse().map_err(io::Error::other)?, version))
        })
        .transpose()
    }

    pub(crate) fn record_flow_origin(&self, origin: &FlowOrigin<'_>, uid: Uuid) -> io::Result<()> {
        let inserted=self.conn.execute("INSERT INTO flow_run_origins(run_uid,principal,request_id,scope,pattern_id,revision,input_revision,fingerprint)
            SELECT ?1,?2,?3,scope,id,rev,?7,?8 FROM flow_revisions WHERE scope=?4 AND id=?5 AND rev=?6 AND deleted=0",
            params![uid.to_string(),origin.principal,origin.request.to_string(),origin.scope,origin.pattern.to_string(),origin.revision.to_string(),origin.input_revision,origin.fingerprint]).map_err(db_err)?;
        if inserted != 1 {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "revision unavailable",
            ));
        }
        self.conn
            .execute(
                "INSERT INTO flow_pins(owner,revision) VALUES(?,?)",
                params![uid.to_string(), origin.revision.to_string()],
            )
            .map_err(db_err)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use poimen_protocol::v2::library::{Edit, Format};
    use std::os::unix::fs::DirBuilderExt;

    #[test]
    fn library_launch_and_receipt_commit_together() {
        let dir = std::env::temp_dir().join(format!("flow-receipt-{}", Uuid::now_v7()));
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let mut db = Store::open(&dir).unwrap();
        let edit = Edit {
            name: "review".into(),
            id: None,
            base: None,
            format: Format::Toml,
            tags: vec![],
        };
        let source = include_str!("../../../../tests/fixtures/flows/relationships-v3.toml");
        let entry = db.library_save("user", &edit, source).unwrap();
        let run = Uuid::now_v7();
        let mut origin = FlowOrigin {
            principal: "local",
            request: Uuid::now_v7(),
            scope: "user",
            pattern: entry.id,
            revision: entry.revision,
            input_revision: "abc",
            fingerprint: "fixture".into(),
            deadline: u64::MAX,
        };
        let start = || -> io::Result<()> {
            db.create_event_run(run, "w1", "review", source, "test", "/tmp", None, 1)?;
            db.record_flow_origin(&origin, run)
        };
        assert!(
            db.event_transaction(|| {
                start()?;
                Err::<(), _>(io::Error::other("fault before commit"))
            })
            .is_err()
        );
        assert!(db.get_event_run(run).unwrap().is_none());
        assert!(db.flow_start_receipt(&origin).unwrap().is_none());
        db.event_transaction(start).unwrap();
        drop(db);
        let db = Store::open(&dir).unwrap();
        assert_eq!(db.flow_start_receipt(&origin).unwrap(), Some((run, 1)));
        origin.fingerprint = "another input revision".into();
        assert_eq!(
            db.flow_start_receipt(&origin).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        drop(db);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
