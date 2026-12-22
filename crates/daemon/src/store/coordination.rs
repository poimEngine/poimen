//! An agent's scope is published before its holder starts, and survives daemon restart.
use super::evidence::{Exchange, Route};
use super::*;
use poimen_protocol::coordination::AgentPolicy;
use serde_json::{Value, json};

pub(crate) struct Scope {
    pub policy: AgentPolicy,
    pub root: String,
    pub depth: u8,
    pub cwd: String,
}

impl Store {
    // Never persist request parameters, authentication material, paths or model output.
    pub(crate) fn audit_denial(
        &self,
        actor: Option<PaneId>,
        operation: &'static str,
    ) -> io::Result<()> {
        let tx = self.conn.unchecked_transaction().map_err(db_err)?;
        tx.execute(
            "INSERT INTO coordination_denials(created_at_ms,actor_pane,operation) VALUES(?1,?2,?3)",
            params![now_ms() as i64, actor.map(|p| p.to_string()), operation],
        )
        .map_err(db_err)?;
        tx.execute(
            "DELETE FROM coordination_denials WHERE id <= ?1",
            [tx.last_insert_rowid() - 1024],
        )
        .map_err(db_err)?;
        tx.commit().map_err(db_err)
    }

    pub(crate) fn bind_agent(
        &self,
        session: SessionId,
        pane: PaneId,
        attempt: uuid::Uuid,
        scope: &Scope,
    ) -> Result<(), RegisterAgentError> {
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(db_err)
            .map_err(RegisterAgentError::Io)?;
        let p = &scope.policy;
        self.register_agent(
            &p.name,
            session,
            pane.workspace(),
            pane,
            p.provider.as_deref(),
            p.role.as_deref(),
            p.model.as_deref(),
            p.worktree_path.as_deref(),
        )?;
        let policy = serde_json::to_string(p)
            .map_err(io::Error::other)
            .map_err(RegisterAgentError::Io)?;
        tx.execute("INSERT INTO agent_policies(pane,session,root,depth,cwd,policy,attempt) VALUES(?1,?2,?3,?4,?5,?6,?7)",
            params![pane.to_string(),session.to_string(),scope.root,scope.depth,scope.cwd,policy,attempt.to_string()])
            .map_err(db_err).map_err(RegisterAgentError::Io)?;
        tx.commit().map_err(db_err).map_err(RegisterAgentError::Io)
    }

    pub(crate) fn unbind_failed_agent(&self, session: SessionId) -> io::Result<()> {
        let tx = self.conn.unchecked_transaction().map_err(db_err)?;
        tx.execute(
            "DELETE FROM agent_policies WHERE session=?1",
            [session.to_string()],
        )
        .map_err(db_err)?;
        tx.execute(
            "DELETE FROM agents WHERE session_id=?1",
            [session.to_string()],
        )
        .map_err(db_err)?;
        tx.commit().map_err(db_err)
    }

    pub(crate) fn is_agent(&self, pane: PaneId) -> io::Result<bool> {
        self.conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM agents WHERE pane_id=?1)",
                [pane.to_string()],
                |r| r.get(0),
            )
            .map_err(db_err)
    }

    pub(crate) fn scope(
        &self,
        pane: PaneId,
        session: SessionId,
        attempt: uuid::Uuid,
    ) -> io::Result<Option<Scope>> {
        let row: Option<(String, String, u8, String)> = self
            .conn
            .query_row(
                "SELECT policy,root,depth,cwd FROM agent_policies WHERE pane=?1 AND session=?2 AND attempt=?3",
                params![pane.to_string(), session.to_string(),attempt.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()
            .map_err(db_err)?;
        row.map(|(policy, root, depth, cwd)| {
            Ok(Scope {
                policy: serde_json::from_str(&policy)?,
                root,
                depth,
                cwd,
            })
        })
        .transpose()
    }

    pub(crate) fn family(&self, root: &str) -> io::Result<BTreeSet<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT session FROM agent_policies WHERE root=?1")
            .map_err(db_err)?;
        stmt.query_map([root], |r| r.get(0))
            .map_err(db_err)?
            .collect::<Result<_, _>>()
            .map_err(db_err)
    }

    // The writer is serialized by the daemon. Both arrival orders use the same transaction:
    // attach at most one message and at most one wait to the exact directed key.
    pub(crate) fn exchange(
        &self,
        producer: PaneId,
        recipient: PaneId,
        key: &str,
        action: Exchange<'_>,
    ) -> io::Result<Value> {
        if producer == recipient
            || producer.workspace() != recipient.workspace()
            || poimen_domain::bus::validate_request_id(key).is_err()
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let tx = self.conn.unchecked_transaction().map_err(db_err)?;
        let from = producer.to_string();
        let to = recipient.to_string();
        let binding = params![from, to, key];
        let register = matches!(action, Exchange::Wait | Exchange::Expect(_));
        let publish = match &action {
            Exchange::Deliver(payload) | Exchange::Submit { payload, .. } => Some(*payload),
            _ => None,
        };
        let fresh = (register || publish.is_some())
            && tx
                .execute(
                    "INSERT INTO agent_deliveries(producer,recipient,result_key) VALUES(?1,?2,?3)
             ON CONFLICT(producer,recipient,result_key) DO NOTHING",
                    binding,
                )
                .map_err(db_err)?
                == 1;
        let row = tx
            .query_row(
                "SELECT wait_id,message_id,payload FROM agent_deliveries
             WHERE producer=?1 AND recipient=?2 AND result_key=?3",
                binding,
                |r| {
                    Ok((
                        r.get::<_, Option<u64>>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(db_err)?;
        let (mut wait_id, mut message_id, mut payload) = row.unwrap_or_default();
        let route = Route {
            from: &from,
            to: &to,
            key,
        };
        let mut evidence = self.check_evidence(&route, &action, fresh, payload.as_deref())?;
        if let Some(text) = publish {
            if let Some(old) = &payload {
                if old != text {
                    return Err(io::ErrorKind::AlreadyExists.into());
                }
            } else {
                let sent = self.send_message(
                    producer.workspace(),
                    producer,
                    Some(recipient),
                    MessageKind::Deliverable,
                    text,
                )?;
                tx.execute(
                    "UPDATE agent_deliveries SET message_id=?4,payload=?5
                    WHERE producer=?1 AND recipient=?2 AND result_key=?3",
                    params![from, to, key, sent.id, text],
                )
                .map_err(db_err)?;
                message_id = Some(sent.id);
                payload = Some(text.to_owned());
            }
        }
        if register && wait_id.is_none() {
            self.insert_wait(
                recipient.workspace(),
                recipient,
                &[producer],
                key,
                message_id.is_some(),
            )?;
            let id = tx.last_insert_rowid() as u64;
            tx.execute(
                "UPDATE agent_deliveries SET wait_id=?4
                WHERE producer=?1 AND recipient=?2 AND result_key=?3",
                params![from, to, key, id],
            )
            .map_err(db_err)?;
            wait_id = Some(id);
        }
        if let (Some(id), Some(message)) = (wait_id, &message_id)
            && (register || publish.is_some())
        {
            if let Some(data) = &mut evidence {
                self.accept_evidence(&route, id, data)?;
            }
            tx.execute(
                "UPDATE agent_waits SET status='resolved',outcome=?2
                WHERE id=?1 AND status='pending'",
                params![id, message],
            )
            .map_err(db_err)?;
        }
        let wait = wait_id
            .map(|id| self.get_wait(WaitId::new(id)))
            .transpose()?
            .flatten();
        tx.commit().map_err(db_err)?;
        let mut result = json!({"producer":from,"recipient":to,"key":key,"message_id":message_id,"payload":payload,"wait":wait});
        if let Some(data) = evidence {
            result["artifact_ref"] = json!(data.artifact_ref(message_id.as_deref()));
            result["evidence"] = json!(data);
        }
        Ok(result)
    }
}
