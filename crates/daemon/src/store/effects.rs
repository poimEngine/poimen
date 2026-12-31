//! Only local, reversible database operations occur inside these transactions.
use super::{ResourceError, Store, now_ms, resources};
use poimen_domain::resource::{Mutation, Rejection, Resource, Spec, Transition};
use poimen_domain::topology::MachineId;
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::{Uuid, Variant};

#[derive(Debug, Clone, Serialize)]
pub enum ResourceCommand {
    RegisterPattern {
        workspace: String,
        compiled: Box<crate::controllers::patterns::CompiledPattern>,
    },
    Execution {
        workspace: String,
        command: poimen_domain::lifecycle::Command,
    },
    Create {
        uid: Uuid,
        kind: String,
        workspace: String,
        name: String,
        spec: Spec,
    },
    Change {
        uid: Uuid,
        expected_version: u64,
        change: Mutation,
    },
    OfferAssignment(super::assignments::AssignmentOffer),
    FinishAssignment {
        uid: Uuid,
        expected_version: u64,
        phase: super::assignments::AssignmentPhase,
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    pub uid: Uuid,
    pub resource_version: u64,
    pub generation: u64,
    pub incarnation: String,
    pub seq: u64,
    pub changed: bool,
    pub message_uid: Option<Uuid>,
}

impl Store {
    /// Actor and authority come from the trusted caller, never the resource document.
    pub fn commit_resource(
        &mut self,
        actor: &str,
        request_id: Uuid,
        authority: &MachineId,
        command: ResourceCommand,
        notify: Option<&MachineId>,
    ) -> Result<Receipt, ResourceError> {
        self.commit_checked(actor, request_id, authority, command, notify, || true)
    }

    /// Check the local RPC's absolute deadline after acquiring the writer and
    /// after staging. Dropping the transaction also rolls back the receipt.
    pub(crate) fn commit_checked(
        &mut self,
        actor: &str,
        request_id: Uuid,
        authority: &MachineId,
        command: ResourceCommand,
        notify: Option<&MachineId>,
        live: impl Fn() -> bool,
    ) -> Result<Receipt, ResourceError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !live() {
            return Err(ResourceError::DeadlineExpired);
        }
        let receipt = stage(&tx, actor, request_id, authority, command, notify)?;
        if !live() {
            return Err(ResourceError::DeadlineExpired);
        }
        tx.commit()?;
        Ok(receipt)
    }
}

fn stage(
    tx: &Transaction<'_>,
    actor: &str,
    request_id: Uuid,
    authority: &MachineId,
    command: ResourceCommand,
    notify: Option<&MachineId>,
) -> Result<Receipt, ResourceError> {
    if actor.trim().is_empty()
        || request_id.get_version_num() != 7
        || request_id.get_variant() != Variant::RFC4122
    {
        return Err(ResourceError::Rejected(Rejection::Invalid));
    }
    let origin = authority.as_str();
    // A retry over the wire recompiles the graph with fresh internal UUIDs.
    // Bind this receipt to the stable request, graph, inputs and launch profile.
    let mut args = match &command {
        ResourceCommand::RegisterPattern {
            workspace,
            compiled,
        } if compiled.launch.is_some() => {
            let plan = compiled.plan();
            let mut key = serde_json::to_value((
                "pattern-v1",
                origin,
                workspace,
                plan.run_uid,
                compiled.revision(),
                &plan.input_revision,
                &plan.goal,
                &compiled.launch,
                notify.map(MachineId::as_str),
            ))?;
            if let (Some(seq), Some(rev)) = (key.as_array_mut(), compiled.source_revision()) {
                seq.push(serde_json::to_value(rev)?);
                if let Some(task) = compiled.backlog_task() {
                    seq.push(serde_json::to_value(task)?);
                }
            }
            key
        }
        // A consultation from a bound pane is conditional on the current
        // version read by the daemon. Replaying a lost reply uses its receipt.
        ResourceCommand::Execution {
            workspace,
            command:
                poimen_domain::lifecycle::Command::Advance {
                    run_uid,
                    action: action @ poimen_domain::lifecycle::Action::Consult { uid, .. },
                    ..
                },
        } if uid == &request_id && actor.contains("/pane:") => {
            serde_json::to_value(("pattern-consult-v1", origin, workspace, run_uid, action))?
        }
        // The daemon observes the latest aggregate version while holding the
        // writer. The question ID is stable across concurrent sibling progress.
        ResourceCommand::Execution {
            workspace,
            command:
                poimen_domain::lifecycle::Command::Advance {
                    run_uid, action, ..
                },
        } if matches!(
            action,
            poimen_domain::lifecycle::Action::Ask { .. }
                | poimen_domain::lifecycle::Action::Answer { .. }
        ) =>
        {
            serde_json::to_value(("work-question-v1", origin, workspace, run_uid, action))?
        }
        _ => serde_json::to_value(("v2", origin, &command, notify.map(MachineId::as_str)))?,
    };
    args.sort_all_objects();
    let digest = format!("{:x}", Sha256::digest(serde_json::to_vec(&args)?));
    let key = request_id.to_string();
    let prior: Option<(String, String)> = tx
        .query_row(
            "SELECT args_digest,receipt FROM effects WHERE actor=?1 AND request_id=?2",
            params![actor, key],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((old, receipt)) = prior {
        if old != digest {
            return Err(ResourceError::IdempotencyConflict);
        }
        return Ok(serde_json::from_str(&receipt)?);
    }

    let (row, changed) = match command {
        ResourceCommand::RegisterPattern {
            workspace,
            compiled,
        } => {
            let workspace = workspace
                .parse()
                .map_err(|_| ResourceError::Rejected(Rejection::Invalid))?;
            if let Some(profile) = &compiled.launch {
                tx.execute(
                    "INSERT INTO managed_patterns(run_uid,profile) VALUES(?1,?2)",
                    params![
                        compiled.plan().run_uid.to_string(),
                        serde_json::to_string(profile)?
                    ],
                )?;
            }
            let (plan, frozen) = compiled.into_parts();
            if let Some(revision) = frozen.source_revision {
                tx.execute(
                    "INSERT INTO flow_pins(owner,revision) VALUES(?,?)",
                    params![plan.run_uid.to_string(), revision.to_string()],
                )?;
            }
            (
                super::lifecycle::apply(
                    tx,
                    authority,
                    workspace,
                    poimen_domain::lifecycle::Command::Create(plan),
                    Some(&frozen),
                )?,
                true,
            )
        }
        ResourceCommand::Execution { workspace, command } => {
            let workspace = workspace
                .parse()
                .map_err(|_| ResourceError::Rejected(Rejection::Invalid))?;
            (
                super::lifecycle::apply(tx, authority, workspace, command, None)?,
                true,
            )
        }
        ResourceCommand::Create {
            uid,
            kind,
            workspace,
            name,
            spec,
        } => {
            let workspace = workspace
                .parse()
                .map_err(|_| ResourceError::Rejected(Rejection::Invalid))?;
            super::lifecycle::check_generic(&spec)?;
            let resource = Resource::new(
                uid,
                kind,
                authority.clone(),
                workspace,
                name,
                spec,
                now_ms() as i64,
            )
            .map_err(ResourceError::Rejected)?;
            resources::insert(tx, &resource)?;
            (resource, true)
        }
        ResourceCommand::Change {
            uid,
            expected_version,
            change,
        } => {
            let (row, op) = resources::apply(tx, uid, authority, expected_version, change)?;
            (row, op != Transition::Unchanged)
        }
        ResourceCommand::OfferAssignment(offer) => {
            let row = super::assignments::stage_offer(tx, authority, offer)?;
            (row, true)
        }
        ResourceCommand::FinishAssignment {
            uid,
            expected_version,
            phase,
            reason,
        } => {
            let (row, op) = super::assignments::stage_finish(
                tx,
                authority,
                uid,
                expected_version,
                phase,
                reason,
            )?;
            (row, op != Transition::Unchanged)
        }
    };
    let (incarnation, seq): (String, u64) = tx.query_row(
        "SELECT incarnation,seq FROM stream_head WHERE origin=?1",
        [origin],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let message_uid = if let Some(target) = notify.filter(|_| changed) {
        let id = Uuid::now_v7();
        tx.execute(
            "INSERT INTO outbox(message_uid,sender,target,ordinal,payload_ref)
            VALUES(?1,?2,?3,?4,?5)",
            params![
                id.to_string(),
                origin,
                target.as_str(),
                seq,
                format!("{origin}/{incarnation}/{seq}")
            ],
        )?;
        Some(id)
    } else {
        None
    };
    let receipt = Receipt {
        uid: row.uid,
        resource_version: row.resource_version,
        generation: row.generation,
        incarnation,
        seq,
        changed,
        message_uid,
    };
    tx.execute("INSERT INTO effects(actor,request_id,args_digest,state,receipt) VALUES(?1,?2,?3,'done',?4)",
        params![actor,key,digest,serde_json::to_string(&receipt)?])?;
    Ok(receipt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, process::Command};

    #[test]
    fn expired_after_staging_rolls_back_rows_and_receipts() {
        let root = std::env::temp_dir().join(format!("expiry-{}", Uuid::now_v7()));
        std::fs::create_dir(&root).unwrap();
        let mut store = Store::open(&root).unwrap();
        let active = std::cell::Cell::new(true);
        let uid = Uuid::now_v7();
        let request = Uuid::now_v7();
        let new = |name: &str| ResourceCommand::Create {
            uid,
            kind: "Task".into(),
            workspace: "w1".into(),
            name: name.into(),
            spec: Spec::new(),
        };
        let err = store
            .commit_checked(
                "operator",
                request,
                &MachineId::local(),
                new("before"),
                None,
                || active.replace(false),
            )
            .unwrap_err();
        assert_eq!(err.code(), "deadline_expired");
        assert_eq!(store.resource(uid).unwrap_err().code(), "not_found");
        let applied = store
            .commit_resource("operator", request, &MachineId::local(), new("after"), None)
            .unwrap();
        assert_eq!(applied.seq, 1);
        assert_eq!(store.resource(uid).unwrap().name, "after");
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn crash_before_commit_leaves_no_effect_or_sequence_gap() {
        let name = "POIMEN_TEST_UNCOMMITTED_STORE";
        if let Some(dir) = std::env::var_os(name) {
            let mut store = Store::open(dir.as_ref()).unwrap();
            let tx = store
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .unwrap();
            let receipt = stage(
                &tx,
                "worker",
                Uuid::now_v7(),
                &MachineId::local(),
                ResourceCommand::Create {
                    uid: Uuid::now_v7(),
                    kind: "Task".into(),
                    workspace: "w1".into(),
                    name: "before commit".into(),
                    spec: Spec::new(),
                },
                Some(&MachineId::local()),
            )
            .unwrap();
            assert!(receipt.message_uid.is_some());
            assert_eq!(receipt.seq, 1);
            // Exit the child without running SQLite or Rust destructors.
            std::process::exit(73);
        }
        let root = std::env::temp_dir().join(format!("journal-{}", Uuid::now_v7()));
        fs::create_dir(&root).unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "store::effects::tests::crash_before_commit_leaves_no_effect_or_sequence_gap",
            ])
            .env(name, &root)
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(73));
        let mut store = Store::open(&root).unwrap();
        for table in [
            "stream_head",
            "resources",
            "changes",
            "event_log",
            "effects",
            "outbox",
        ] {
            let count: i64 = store
                .conn
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(count, 0, "{table}");
        }
        let receipt = store
            .commit_resource(
                "worker",
                Uuid::now_v7(),
                &MachineId::local(),
                ResourceCommand::Create {
                    uid: Uuid::now_v7(),
                    kind: "Task".into(),
                    workspace: "w1".into(),
                    name: "committed".into(),
                    spec: Spec::new(),
                },
                None,
            )
            .unwrap();
        assert_eq!(receipt.seq, 1);
        drop(store);
        fs::remove_dir_all(root).unwrap();
    }
}
