use super::{Store, db_err};
use poimen_protocol::{library_mesh::NodeRef, v2::context::Scope};
use rusqlite::{OptionalExtension, params};
use std::io;
use uuid::Uuid;

pub(crate) struct Remote {
    pub node: NodeRef,
    pub context: Scope,
    pub confirmation: String,
    pub ceiling: String,
    pub phase: String,
    pub policy: Option<String>,
    pub local: bool,
}

/// Keep the exact context attempt tied to one previously unadmitted ticket. No
/// approval for a thread can authorize a sibling node, revision or workspace.
impl Store {
    pub(crate) fn bind_flow_remote(
        &self,
        ticket: Uuid,
        context: &Scope,
        confirm: &str,
        node: &NodeRef,
        ceiling: &str,
        policy: Option<&str>,
    ) -> Result<(), &'static str> {
        if policy.is_some_and(|p| poimen_config::validate_slug(p).is_err()) {
            return Err("invalid_request");
        }
        let grant = self.context(context.attempt)?;
        if grant.scope != *context
            || grant.confirm.as_deref() != Some(confirm)
            || grant.state != "preview"
        {
            return Err("forbidden");
        }
        node.scope.key()?;
        let local = self
            .mesh_project_config(&node.scope)
            .map_err(|_| "forbidden")?;
        let library = match local {
            Some(path) => format!(
                "project:{}",
                path.parent()
                    .and_then(|p| p.parent())
                    .and_then(|p| p.to_str())
                    .ok_or("forbidden")?
            ),
            None => "user".into(),
        };
        let row:Option<(String,String,String)> = self.conn.query_row(
            "SELECT r.flow_json,r.run_uid,r.cwd FROM flow_tickets t JOIN event_pattern_runs r USING(run_uid)
             JOIN flow_run_origins o USING(run_uid) WHERE t.attempt_uid=? AND t.node_id=? AND r.workspace=?
             AND t.state IN ('dormant','ready') AND r.state IN ('running','paused')
             AND o.scope=? AND o.revision=?",
            params![ticket.to_string(),node.node,context.workspace,library,node.revision],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional().map_err(|_|"internal")?;
        let (flow, run, cwd) = row.ok_or("invalid_state")?;
        let local_thread = self.thread(context.thread).map_err(|e| e.code())?;
        if local_thread.cwd != std::path::Path::new(&cwd) {
            return Err("forbidden");
        }
        let flow =
            poimen_domain::flow::Flow::from_json(flow.as_bytes()).map_err(|_| "invalid_state")?;
        let n = flow
            .nodes
            .iter()
            .find(|n| n.id == node.node)
            .ok_or("forbidden")?;
        if n.role != context.role || n.vendor.as_ref().is_some_and(|v| v != &context.provider) {
            return Err("forbidden");
        }
        let mut limit = poimen_config::PermissionCeiling::parse_str(ceiling).ok_or("forbidden")?;
        if let Some(review) = self
            .event_bindings(run.parse().map_err(|_| "internal")?)
            .map_err(|_| "internal")?
        {
            let data: serde_json::Value = serde_json::from_str(&review).map_err(|_| "internal")?;
            let approved = data.get(&node.node).ok_or("forbidden")?;
            // A deferred node has no reviewed local binding for the idle-host path.
            if policy.is_some() && approved["placement"] == "awaiting_remote_approval" {
                return Err("invalid_request");
            }
            let reviewed = approved["ceiling"]
                .as_str()
                .and_then(poimen_config::PermissionCeiling::parse_str)
                .ok_or("forbidden")?;
            limit = limit.min(reviewed);
            if data
                .get(&node.node)
                .and_then(|r| r.get("provider"))
                .and_then(|v| v.as_str())
                != Some(&context.provider)
            {
                return Err("forbidden");
            }
        }

        let ceiling = limit.as_str();
        let reference = serde_json::to_string(node).map_err(|_| "invalid_request")?;
        let tx = self.conn.unchecked_transaction().map_err(|_| "internal")?;
        let inserted=tx.execute("INSERT INTO flow_remote_attempts(ticket,context_attempt,assignment,node,confirmation,ceiling) VALUES(?,?,?,?,?,?)
            ON CONFLICT DO NOTHING",params![ticket.to_string(),context.attempt.to_string(),context.assignment.to_string(),reference,confirm,ceiling]).map_err(|_|"internal")?;
        if inserted==0 && !tx.query_row("SELECT EXISTS(SELECT 1 FROM flow_remote_attempts WHERE ticket=? AND context_attempt=? AND node=? AND confirmation=? AND ceiling=?)",
            params![ticket.to_string(),context.attempt.to_string(),reference,confirm,ceiling],|r|r.get::<_,bool>(0)).map_err(|_|"internal")? {return Err("conflict");}
        if inserted == 1
            && let Some(name) = policy
        {
            tx.execute(
                "INSERT INTO flow_remote_policies(ticket,policy) VALUES(?,?)",
                params![ticket.to_string(), name],
            )
            .map_err(|_| "internal")?;
        }
        let existing = tx
            .query_row(
                "SELECT policy FROM flow_remote_policies WHERE ticket=?",
                [ticket.to_string()],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(|_| "internal")?;
        if existing.as_deref() != policy {
            return Err("conflict");
        }
        tx.commit().map_err(|_| "internal")?;
        Ok(())
    }

    pub(crate) fn flow_owner_for_context(&self, attempt: Uuid) -> io::Result<Option<String>> {
        self.conn
            .query_row(
                "SELECT ticket FROM flow_remote_attempts WHERE context_attempt=?",
                [attempt.to_string()],
                |r| r.get(0),
            )
            .optional()
            .map_err(db_err)
    }
    pub(crate) fn flow_remote(&self, ticket: Uuid) -> io::Result<Option<Remote>> {
        let row:Option<(String,String,String,String,String)>=self.conn.query_row("SELECT context_attempt,node,confirmation,ceiling,phase FROM flow_remote_attempts WHERE ticket=?",[ticket.to_string()],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?))).optional().map_err(db_err)?;
        let preference: Option<(String, bool)> = self
            .conn
            .query_row(
                "SELECT policy,local_owned FROM flow_remote_policies WHERE ticket=?",
                [ticket.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(db_err)?;
        row.map(|(attempt, node, confirmation, ceiling, phase)| {
            Ok(Remote {
                context: self
                    .context(attempt.parse().map_err(io::Error::other)?)
                    .map_err(io::Error::other)?
                    .scope,
                node: serde_json::from_str(&node).map_err(io::Error::other)?,
                confirmation,
                ceiling,
                phase,
                policy: preference.as_ref().map(|p| p.0.clone()),
                local: preference.is_some_and(|p| p.1),
            })
        })
        .transpose()
    }
    pub(crate) fn flow_remote_launch_live(&self, ticket: Uuid) -> io::Result<bool> {
        self.conn.query_row("SELECT EXISTS(SELECT 1 FROM flow_remote_attempts d JOIN flow_tickets t ON d.ticket=t.attempt_uid JOIN event_pattern_runs r USING(run_uid) WHERE d.ticket=? AND r.state='running' AND t.state='started' AND d.phase='dispatching')",[ticket.to_string()],|r|r.get(0)).map_err(db_err)
    }
    pub(crate) fn mark_flow_remote(&self, ticket: Uuid, phase: &str, now: i64) -> io::Result<()> {
        self.conn
            .execute(
                "UPDATE flow_remote_attempts SET phase=?,due=? WHERE ticket=?",
                params![phase, now, ticket.to_string()],
            )
            .map_err(db_err)?;
        Ok(())
    }
    pub(crate) fn due_flow_remote(&self, now: i64) -> io::Result<Option<(Uuid, Uuid, String)>> {
        let row:Option<(String,String,String)>=self.conn.query_row("SELECT d.ticket,t.run_uid,r.state FROM flow_remote_attempts d JOIN flow_tickets t ON t.attempt_uid=d.ticket JOIN event_pattern_runs r USING(run_uid) WHERE d.phase NOT IN ('finished','cancelled') AND d.due<=? AND (r.state IN ('failed','stopped','done') OR (t.state='started' AND r.state='running' AND d.phase='waiting') OR d.phase IN ('dispatching','running','uncertain','cancelling')) ORDER BY d.due,d.ticket LIMIT 1",[now],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional().map_err(db_err)?;
        row.map(|(t, r, state)| {
            Ok((
                t.parse().map_err(io::Error::other)?,
                r.parse().map_err(io::Error::other)?,
                state,
            ))
        })
        .transpose()
    }
}

impl Store {
    pub(crate) fn remote_wait_reason(&self, ticket: Uuid, reason: &str) -> io::Result<()> {
        self.conn
            .execute(
                "UPDATE flow_tickets SET reason=? WHERE attempt_uid=? AND state='started'",
                params![reason, ticket.to_string()],
            )
            .map_err(db_err)?;
        Ok(())
    }

    pub(crate) fn begin_remote_if_available(&self, ticket: Uuid) -> io::Result<bool> {
        let changed=self.conn.execute("UPDATE flow_remote_attempts SET phase='dispatching'
            WHERE ticket=? AND phase='waiting' AND EXISTS(SELECT 1 FROM flow_tickets t JOIN event_pattern_runs r USING(run_uid)
            JOIN flow_schedules s USING(run_uid) WHERE t.attempt_uid=flow_remote_attempts.ticket AND r.state='running' AND t.state='started' AND
            (SELECT count(*) FROM flow_tickets a WHERE a.run_uid=t.run_uid AND (a.state='dispatching' OR (a.state='started' AND (
            EXISTS(SELECT 1 FROM session_attempts p WHERE p.attempt_uid=a.attempt_uid AND p.state<>'released') OR
            EXISTS(SELECT 1 FROM flow_native_turns v WHERE v.attempt_uid=a.attempt_uid AND v.phase IN ('offered','sent')) OR
            EXISTS(SELECT 1 FROM flow_remote_attempts d WHERE d.ticket=a.attempt_uid AND d.phase IN ('dispatching','running','uncertain','cancelling')))) )) <s.max_concurrent)",[ticket.to_string()]).map_err(db_err)?;
        Ok(changed == 1)
    }

    pub(crate) fn finish_remote_flow(
        &self,
        ticket: Uuid,
        run: Uuid,
        receipt: &super::results::ResultReceiptRecord,
        now: i64,
    ) -> io::Result<()> {
        self.event_transaction(||{
            let Some(t)=self.flow_tickets(run)?.into_iter().find(|t|t.attempt_uid==ticket) else {return Err(io::Error::other("missing remote ticket"))};
            let r=self.get_event_run(run)?.ok_or_else(||io::Error::other("missing remote run"))?;
            if r.state!=super::event_runs::EventRunState::Running{return Ok(());}
            let body:Option<String>=self.conn.query_row("SELECT body FROM flow_remote_results WHERE context_attempt=? AND result_uid=?",params![receipt.attempt_uid.to_string(),receipt.result_uid.to_string()],|row|row.get(0)).optional().map_err(db_err)?;
            let result=body.as_deref().and_then(|b|serde_json::from_str::<super::flow_native::ResultBody>(b).ok());
            let Some(result)=result.filter(|r|r.complete.is_some()) else {
                self.mark_flow_remote(ticket,"finished",now)?;
                return self.set_event_run_state(run,super::event_runs::EventRunState::Stalled,Some("Remote evidence received without a completed node result. Inspect the scoped receipt."),now);
            };
            self.apply_flow_result(ticket,None,run,&t.agent_name,&t.node_id,&r.workspace,result,now)?;
            self.conn.execute("DELETE FROM flow_remote_results WHERE context_attempt=?",[receipt.attempt_uid.to_string()]).map_err(db_err)?;
            self.mark_flow_remote(ticket,"finished",now)
        })
    }
}

impl Store {
    pub(crate) fn select_local_flow(&self, ticket: Uuid) -> io::Result<()> {
        self.event_transaction(|| {
            self.conn
                .execute(
                    "UPDATE flow_remote_policies SET local_owned=1 WHERE ticket=?",
                    [ticket.to_string()],
                )
                .map_err(db_err)?;
            self.conn.execute("UPDATE flow_tickets SET state='ready',reason=NULL WHERE attempt_uid=? AND state='started' AND EXISTS(SELECT 1 FROM flow_remote_attempts WHERE ticket=flow_tickets.attempt_uid AND phase='waiting')",[ticket.to_string()]).map_err(db_err)?;
            self.mark_flow_remote(ticket, "finished", 0)?;
            Ok(())
        })
    }
    pub(crate) fn flow_policy_inputs(
        &self,
        attempt: Uuid,
        policy: &str,
    ) -> io::Result<(u64, bool, u32)> {
        let (bytes,sensitive)=self.conn.query_row("SELECT coalesce(sum(length(content)),0),coalesce(max(
            instr(lower(CAST(content AS TEXT)),'private key-----')>0 OR instr(lower(CAST(content AS TEXT)),'password=')>0 OR instr(lower(CAST(content AS TEXT)),'api_key=')>0 OR instr(lower(CAST(content AS TEXT)),'authorization: bearer ')>0 OR instr(lower(CAST(content AS TEXT)),'token=')>0),0) FROM context_inputs WHERE attempt=?",[attempt.to_string()],|r|Ok((r.get(0)?,r.get(1)?))).map_err(db_err)?;
        let extra:u32=self.conn.query_row("SELECT count(*) FROM flow_remote_attempts d JOIN flow_remote_policies p USING(ticket) WHERE p.policy=? AND d.phase IN ('running','dispatching','uncertain','cancelling') AND d.context_attempt<>?",params![policy,attempt.to_string()],|r|r.get(0)).map_err(db_err)?;
        Ok((
            bytes,
            sensitive,
            self.active_capacity(policy, attempt)?.saturating_add(extra),
        ))
    }
}
