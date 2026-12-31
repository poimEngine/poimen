//! Evidence lives with its delivery, independently of inbox retention.
use super::{ResourceError, Store, db_err, now_ms};
use poimen_domain::bus::Requirement;
use poimen_domain::{
    lifecycle::{Evidence as Output, Fault},
    topology::WorkspaceId,
};
use rusqlite::{OptionalExtension, Transaction, params};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::io;
use uuid::Uuid;

pub(crate) enum Exchange<'a> {
    Read,
    Wait,
    Deliver(&'a str),
    Expect(Requirement<'a>),
    Submit {
        spec: Requirement<'a>,
        attempt: Uuid,
        payload: &'a str,
        sha256: &'a str,
    },
}

#[derive(Serialize)]
pub(crate) struct Evidence {
    attempt_uid: String,
    input_revision: String,
    format: String,
    sha256: Option<String>,
    accepted_at_ms: Option<i64>,
    acknowledged_at_ms: Option<i64>,
}

const PREFIX: &str = "poimen:message:";

impl Evidence {
    pub(super) fn artifact_ref(&self, message_id: Option<&str>) -> Option<String> {
        self.accepted_at_ms?;
        Some(format!(
            "{PREFIX}{}:sha256:{}",
            message_id?,
            self.sha256.as_deref()?
        ))
    }
}

/// A controller confirms process completion separately. For local agent attempts
/// the run writer verifies the accepted message again inside its own transaction.
pub(super) fn verify_output(
    tx: &Transaction<'_>,
    workspace: WorkspaceId,
    output: &Output,
) -> Result<(), ResourceError> {
    let reject = || ResourceError::Lifecycle(Fault::InvalidEvidence);
    let attempt = output.attempt_uid.to_string();
    if output.artifact_ref.starts_with("poimen:pattern:") {
        return super::patterns::verify_result(tx, workspace, output);
    }
    let Some(reference) = output.artifact_ref.strip_prefix(PREFIX) else {
        // Other trusted producers keep their existing external artifact contract.
        if tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM agent_policies WHERE attempt=?1)",
            [attempt],
            |r| r.get::<_, bool>(0),
        )? {
            return Err(reject());
        }
        return Ok(());
    };
    let (message, digest) = reference.split_once(":sha256:").ok_or_else(reject)?;
    let payload: String = tx
        .query_row(
            "SELECT d.payload FROM agent_deliveries d
         JOIN agent_evidence e USING(producer,recipient,result_key)
         JOIN agent_policies p ON p.pane=d.producer AND p.attempt=e.attempt_uid
         JOIN agent_waits w ON w.id=d.wait_id AND w.waiter_pane=d.recipient
         WHERE d.message_id=?1 AND e.sha256=?2 AND e.attempt_uid=?3
         AND e.input_revision=?4 AND e.format=?5 AND e.accepted_at_ms IS NOT NULL
         AND w.workspace=?6 AND w.status='resolved' AND w.outcome=d.message_id",
            params![
                message,
                digest,
                attempt,
                output.input_revision,
                output.format,
                workspace.to_string()
            ],
            |r| r.get(0),
        )
        .optional()?
        .ok_or_else(reject)?;
    verify(
        Requirement {
            input_revision: &output.input_revision,
            format: &output.format,
        },
        &payload,
        digest,
    )
    .map_err(|_| reject())
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid evidence")
}

fn verify(spec: Requirement<'_>, text: &str, digest: &str) -> io::Result<()> {
    if !spec.accepts(text) || digest != format!("{:x}", Sha256::digest(text.as_bytes())) {
        return Err(invalid());
    }
    Ok(())
}

pub(super) struct Route<'a> {
    pub from: &'a str,
    pub to: &'a str,
    pub key: &'a str,
}

impl Store {
    /// Called only inside exchange's transaction. Bind to the producer's persisted
    /// attempt, never to an identifier supplied in a message or tool argument.
    pub(super) fn check_evidence(
        &self,
        route: &Route<'_>,
        action: &Exchange<'_>,
        fresh: bool,
        stored_payload: Option<&str>,
    ) -> io::Result<Option<Evidence>> {
        use Exchange::*;
        let Route { from, to, key } = *route;
        let binding = params![from, to, key];
        let saved = self
            .conn
            .query_row(
                "SELECT attempt_uid,input_revision,format,sha256,accepted_at_ms,acknowledged_at_ms
             FROM agent_evidence WHERE producer=?1 AND recipient=?2 AND result_key=?3",
                binding,
                |r| {
                    Ok(Evidence {
                        attempt_uid: r.get(0)?,
                        input_revision: r.get(1)?,
                        format: r.get(2)?,
                        sha256: r.get(3)?,
                        accepted_at_ms: r.get(4)?,
                        acknowledged_at_ms: r.get(5)?,
                    })
                },
            )
            .optional()
            .map_err(db_err)?;
        let requested = match action {
            Expect(spec) | Submit { spec, .. } => Some(*spec),
            Read => None,
            Wait | Deliver(_) if saved.is_some() => return Err(io::ErrorKind::AlreadyExists.into()),
            Wait | Deliver(_) => return Ok(None),
        };
        if saved.is_none() && requested.is_none() {
            return Ok(None);
        }
        let current: String = self
            .conn
            .query_row(
                "SELECT attempt FROM agent_policies WHERE pane=?1",
                [from],
                |r| r.get(0),
            )
            .optional()
            .map_err(db_err)?
            .ok_or_else(invalid)?;
        let mut evidence = match saved {
            Some(data) => data,
            None if fresh => {
                let spec = requested.ok_or_else(invalid)?;
                if !spec.valid() {
                    return Err(invalid());
                }
                self.conn.execute(
                    "INSERT INTO agent_evidence(producer,recipient,result_key,attempt_uid,input_revision,format)
                     VALUES(?1,?2,?3,?4,?5,?6)",
                    params![from,to,key,current,spec.input_revision,spec.format]
                ).map_err(db_err)?;
                Evidence {
                    attempt_uid: current.clone(),
                    input_revision: spec.input_revision.into(),
                    format: spec.format.into(),
                    sha256: None,
                    accepted_at_ms: None,
                    acknowledged_at_ms: None,
                }
            }
            // Never promote an unverified legacy message into a verified result.
            None => return Err(invalid()),
        };
        let spec = Requirement {
            format: &evidence.format,
            input_revision: &evidence.input_revision,
        };
        if evidence.attempt_uid != current || !spec.valid() || requested.is_some_and(|r| r != spec)
        {
            return Err(invalid());
        }
        match (stored_payload, evidence.sha256.as_deref()) {
            (Some(text), Some(digest)) => verify(spec, text, digest)?,
            (None, None) if evidence.accepted_at_ms.is_none() => (),
            _ => return Err(invalid()),
        }
        if let Submit {
            attempt,
            payload,
            sha256,
            ..
        } = action
        {
            if attempt.to_string() != current {
                return Err(invalid());
            }
            verify(spec, payload, sha256)?;
            if stored_payload.is_none() {
                self.conn
                    .execute(
                        "UPDATE agent_evidence SET sha256=?4
                     WHERE producer=?1 AND recipient=?2 AND result_key=?3",
                        params![from, to, key, sha256],
                    )
                    .map_err(db_err)?;
                evidence.sha256 = Some((*sha256).to_owned());
            }
        }
        Ok(Some(evidence))
    }

    pub(super) fn accept_evidence(
        &self,
        route: &Route<'_>,
        wait_id: u64,
        evidence: &mut Evidence,
    ) -> io::Result<()> {
        let ts = now_ms() as i64;
        let n = self
            .conn
            .execute(
                "UPDATE agent_evidence SET accepted_at_ms=?4 WHERE producer=?1 AND recipient=?2
             AND result_key=?3 AND sha256 IS NOT NULL AND accepted_at_ms IS NULL
             AND EXISTS(SELECT 1 FROM agent_waits WHERE id=?5 AND status='pending')",
                params![route.from, route.to, route.key, ts, wait_id],
            )
            .map_err(db_err)?;
        if n == 1 {
            evidence.accepted_at_ms = Some(ts);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{AckResult, WaitStatusInfo};
    use poimen_domain::topology::PaneId;
    use rusqlite::Connection;

    fn setup() -> (Store, PaneId, PaneId, Uuid) {
        let conn = Connection::open_in_memory().unwrap();
        Store::initialize(&conn).unwrap();
        let attempt = Uuid::now_v7();
        conn.execute(
            "INSERT INTO agent_policies VALUES('w1:p1','s1',?1,'s1',0,'.','{}')",
            [attempt.to_string()],
        )
        .unwrap();
        let db = Store {
            conn,
            mailbox_writes: Default::default(),
            _writer: std::fs::File::open(".").unwrap(),
        };
        (
            db,
            "w1:p1".parse().unwrap(),
            "w1:p2".parse().unwrap(),
            attempt,
        )
    }

    const SPEC: Requirement<'static> = Requirement {
        format: "text",
        input_revision: "v9",
    };
    fn submit(attempt: Uuid, digest: &str) -> Exchange<'_> {
        Exchange::Submit {
            spec: SPEC,
            attempt,
            payload: "ok",
            sha256: digest,
        }
    }

    #[test]
    fn canvas_evidence_keeps_its_attempt_after_the_worker_stops() {
        let (db, a, b, attempt) = setup();
        let uid = Uuid::now_v7();
        db.create_event_run(uid, "w1", "flow", "{}", "test", ".", None, 1)
            .unwrap();
        db.conn.execute("INSERT INTO event_pattern_agents
            (run_uid,node_id,replica_index,agent_name,role,pane_id,session_id,is_starter,consumer_group,consumes_json,publishes_json,updated_at_ms)
            VALUES(?,'check',0,'check','reviewer','w1:p1','s1',1,'check','[]','[]',1)",[uid.to_string()]).unwrap();
        let digest = format!("{:x}", Sha256::digest("ok"));
        db.exchange(a, b, "result", Exchange::Expect(SPEC)).unwrap();
        db.exchange(a, b, "result", submit(attempt, &digest))
            .unwrap();
        db.conn.execute("DELETE FROM agent_policies", []).unwrap();
        let data = db.canvas_evidence(uid, "check").unwrap();
        assert_eq!(data["evidence"][0]["attempt"], attempt.to_string());
        assert_eq!(data["evidence"][0]["sha256"], digest);
        assert_eq!(data["evidence"][0]["preview"], "ok");
        assert!(db.exchange(a, b, "late", submit(attempt, &digest)).is_err());
        assert_eq!(db.canvas_evidence(uid, "check").unwrap(), data);
        assert_eq!(
            db.canvas_evidence(Uuid::now_v7(), "check").unwrap()["evidence"],
            serde_json::json!([])
        );
    }

    #[test]
    fn early_payload_is_revalidated_and_survives_eviction() {
        let (db, a, b, attempt) = setup();
        let digest = format!("{:x}", Sha256::digest("ok"));
        let row = db.exchange(a, b, "k", submit(attempt, &digest)).unwrap();
        assert!(row["wait"].is_null());
        let id = row["message_id"].as_str().unwrap().parse().unwrap();
        db.conn.execute("DELETE FROM agent_messages", []).unwrap();
        assert_eq!(db.ack_message(id, a).unwrap(), AckResult::NotFound);
        assert_eq!(db.ack_message(id, b).unwrap(), AckResult::Acked);
        db.conn
            .execute("UPDATE agent_deliveries SET payload='tampered'", [])
            .unwrap();
        assert!(db.exchange(a, b, "k", Exchange::Expect(SPEC)).is_err());
        assert!(db.list_waits(a.workspace(), None).unwrap().is_empty());
        db.conn
            .execute("UPDATE agent_deliveries SET payload='ok'", [])
            .unwrap();
        let accepted = db.exchange(a, b, "k", Exchange::Expect(SPEC)).unwrap();
        assert_eq!(accepted["wait"]["outcome"], row["message_id"]);
        assert!(accepted["evidence"]["acknowledged_at_ms"].is_number());
        assert!(accepted["evidence"]["accepted_at_ms"].is_number());
        assert_eq!(db.ack_message(id, b).unwrap(), AckResult::Acked);
        assert_eq!(
            accepted,
            db.exchange(a, b, "k", submit(attempt, &digest)).unwrap()
        );
    }

    #[test]
    fn failed_acceptance_rolls_back_message_delivery_and_receipt() {
        let (db, a, b, attempt) = setup();
        let pending = db.exchange(a, b, "k", Exchange::Expect(SPEC)).unwrap();
        let digest = format!("{:x}", Sha256::digest("ok"));
        db.conn
            .execute_batch(
                "CREATE TRIGGER fail_wait BEFORE UPDATE ON agent_waits
           BEGIN SELECT RAISE(ABORT,'simulated failure'); END;",
            )
            .unwrap();
        assert!(db.exchange(a, b, "k", submit(attempt, &digest)).is_err());
        assert_eq!(pending, db.exchange(a, b, "k", Exchange::Read).unwrap());
        assert!(
            db.read_messages(b.workspace(), b, false, None)
                .unwrap()
                .is_empty()
        );
        db.conn.execute_batch("DROP TRIGGER fail_wait").unwrap();
        let done = db.exchange(a, b, "k", submit(attempt, &digest)).unwrap();
        assert_eq!(done["wait"]["status"], "resolved");
        assert_eq!(done["wait"]["id"], pending["wait"]["id"]);
    }

    #[test]
    fn stale_attempt_and_legacy_writes_cannot_resolve_evidence() {
        let (db, a, b, attempt) = setup();
        let pending = db.exchange(a, b, "k", Exchange::Expect(SPEC)).unwrap();
        let digest = format!("{:x}", Sha256::digest("ok"));
        let other = Uuid::now_v7();
        assert!(db.exchange(a, b, "k", submit(other, &digest)).is_err());
        assert!(
            db.conn
                .execute("UPDATE agent_deliveries SET payload='unverified'", [])
                .is_err()
        );
        assert!(
            db.conn
                .execute("UPDATE agent_waits SET status='resolved'", [])
                .is_err()
        );
        assert_eq!(pending, db.exchange(a, b, "k", Exchange::Read).unwrap());
        db.conn
            .execute("UPDATE agent_policies SET attempt=?1", [other.to_string()])
            .unwrap();
        for uid in [attempt, other] {
            assert!(db.exchange(a, b, "k", submit(uid, &digest)).is_err());
        }
        assert_eq!(
            db.list_waits(b.workspace(), None).unwrap()[0].status,
            WaitStatusInfo::Pending
        );
    }

    #[test]
    fn cycles_include_manual_multi_target_and_keyed_edges_only_while_pending() {
        let (db, a, b, _) = setup();
        let c = "w1:p3".parse().unwrap();
        let d = "w1:p4".parse().unwrap();
        let ws = a.workspace();
        assert!(db.register_wait(ws, a, &[a], "self").is_err());
        let wait = db.register_wait(ws, a, &[d, b], "both").unwrap();
        db.exchange(c, b, "next", Exchange::Wait).unwrap();
        assert!(db.register_wait(ws, c, &[a], "cycle").is_err());
        assert!(db.exchange(a, c, "cycle", Exchange::Expect(SPEC)).is_err());
        assert_eq!(db.list_waits(ws, None).unwrap().len(), 2);
        // An early result never blocks, so a reverse edge here is harmless.
        db.exchange(a, c, "ready", Exchange::Deliver("ok")).unwrap();
        let ready = db.exchange(a, c, "ready", Exchange::Wait).unwrap();
        assert_eq!(ready["wait"]["status"], "resolved");
        db.update_wait(wait.id.parse().unwrap(), WaitStatusInfo::Canceled, "stop")
            .unwrap();
        db.exchange(a, c, "cycle", Exchange::Expect(SPEC)).unwrap();
    }

    #[test]
    fn run_writer_requires_a_verified_receipt_for_the_active_agent_attempt() {
        use crate::store::ResourceCommand;
        use poimen_domain::{
            lifecycle::{Action, Command, Node, Plan},
            topology::MachineId,
        };
        let (mut db, a, b, attempt) = setup();
        let task_uid = Uuid::now_v7();
        let run_uid = Uuid::now_v7();
        let node_uid = Uuid::now_v7();
        let apply = |db: &mut Store, request, command| {
            db.commit_resource(
                "controller",
                request,
                &MachineId::local(),
                ResourceCommand::Execution {
                    workspace: a.workspace().to_string(),
                    command,
                },
                None,
            )
        };
        let create = Command::Create(Plan {
            task_uid,
            run_uid,
            goal: "review".into(),
            input_revision: "v9".into(),
            nodes: vec![Node {
                uid: node_uid,
                name: "check".into(),
                format: "text".into(),
            }],
            dependencies: vec![],
        });
        apply(&mut db, Uuid::now_v7(), create).unwrap();
        let advance = |expected_version, action| Command::Advance {
            run_uid,
            expected_version,
            action,
        };
        apply(&mut db, Uuid::now_v7(), advance(1, Action::Begin)).unwrap();
        apply(
            &mut db,
            Uuid::now_v7(),
            advance(
                2,
                Action::Start {
                    node_uid,
                    attempt_uid: attempt,
                },
            ),
        )
        .unwrap();
        let digest = format!("{:x}", Sha256::digest("ok"));
        let row = db.exchange(a, b, "k", submit(attempt, &digest)).unwrap();
        let uid = Uuid::now_v7();
        let accept = |artifact_ref: String| {
            advance(
                3,
                Action::Accept(Output {
                    uid,
                    task_uid,
                    node_uid,
                    attempt_uid: attempt,
                    input_revision: "v9".into(),
                    format: "text".into(),
                    artifact_ref,
                }),
            )
        };
        let artifact = format!(
            "{PREFIX}{}:sha256:{digest}",
            row["message_id"].as_str().unwrap()
        );
        for reference in ["other".to_string(), artifact.clone()] {
            assert_eq!(
                apply(&mut db, Uuid::now_v7(), accept(reference))
                    .unwrap_err()
                    .code(),
                "invalid_evidence"
            );
        }
        let accepted = db.exchange(a, b, "k", Exchange::Expect(SPEC)).unwrap();
        assert_eq!(accepted["artifact_ref"], artifact);
        assert_eq!(
            apply(&mut db, Uuid::now_v7(), accept(format!("{artifact}0")))
                .unwrap_err()
                .code(),
            "invalid_evidence"
        );
        let request = Uuid::now_v7();
        let result = apply(&mut db, request, accept(artifact.clone())).unwrap();
        assert_eq!(result, apply(&mut db, request, accept(artifact)).unwrap());
        assert_eq!(db.resource(node_uid).unwrap().status.phase, "done");
        assert_eq!(db.resource(uid).unwrap().status.phase, "retained");
    }

    #[test]
    fn same_key_from_another_producer_and_pre_upgrade_messages_stay_separate() {
        let (db, a, b, attempt) = setup();
        let c: PaneId = "w1:p3".parse().unwrap();
        let other = Uuid::now_v7();
        db.conn
            .execute(
                "INSERT INTO agent_policies VALUES('w1:p3','s3',?1,'s3',0,'.','{}')",
                [other.to_string()],
            )
            .unwrap();
        db.conn
            .execute_batch(
                "DROP TRIGGER guard_evidence_resolution;
            DROP TRIGGER guard_evidence_payload; DROP TABLE agent_evidence;
            INSERT INTO agent_deliveries(producer,recipient,result_key,message_id,payload)
            VALUES('w1:p1','w1:p2','old','m17','ok');",
            )
            .unwrap();
        Store::initialize(&db.conn).unwrap();
        assert_eq!(
            db.exchange(a, b, "old", Exchange::Wait).unwrap()["payload"],
            "ok"
        );
        assert!(db.exchange(a, b, "old", Exchange::Expect(SPEC)).is_err());

        let digest = format!("{:x}", Sha256::digest("ok"));
        let pending = db.exchange(a, b, "same", Exchange::Expect(SPEC)).unwrap();
        let unrelated = db.exchange(c, b, "same", submit(other, &digest)).unwrap();
        assert!(unrelated["wait"].is_null());
        assert_eq!(pending, db.exchange(a, b, "same", Exchange::Read).unwrap());
        let done = db.exchange(a, b, "same", submit(attempt, &digest)).unwrap();
        assert_ne!(unrelated["message_id"], done["message_id"]);
        assert_eq!(done["wait"]["outcome"], done["message_id"]);
    }
}
