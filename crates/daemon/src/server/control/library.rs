mod review;
use super::{Outcome, Session, lock};
use crate::store::library::{Change, valid_edit};
use poimen_protocol::v2::{
    Reply,
    library::{Answer, CHUNK_BYTES, Command, Edit, Scope},
};
use std::path::{Path, PathBuf};
use uuid::Uuid;

pub(super) struct Pending {
    id: Uuid,
    workspace: String,
    scope: String,
    edit: Edit,
    text: String,
}

fn location(scope: &Scope) -> Outcome<(String, PathBuf)> {
    match scope {
        Scope::Bundled => Ok((crate::store::library::BUNDLED_SCOPE.into(), PathBuf::new())),
        Scope::User => {
            let root = poimen_config::config_root(
                std::env::var_os("XDG_CONFIG_HOME").as_deref(),
                std::env::var_os("HOME").as_deref(),
            )
            .map_err(|_| "invalid_catalog")?;
            Ok(("user".into(), root.join("poimen/patterns")))
        }
        Scope::Project { root } => {
            let dir = Path::new(root);
            if !dir.is_absolute()
                || !dir.is_dir()
                || dir.canonicalize().as_deref().ok() != Some(dir)
            {
                return Err("invalid_cwd");
            }
            Ok((format!("project:{root}"), dir.join(".poimen/patterns")))
        }
    }
}
impl Session<'_> {
    pub(super) fn library(
        &mut self,
        conn: &std::os::unix::net::UnixStream,
        workspace: &str,
        scope: Scope,
        cmd: Command,
        deadline: u64,
    ) -> Outcome<Reply> {
        if self.client {
            return Err("forbidden");
        }
        self.operator(workspace)?;
        let bundled = matches!(scope, Scope::Bundled);
        if bundled {
            if !matches!(
                &cmd,
                Command::Lookup { .. }
                    | Command::Gallery { .. }
                    | Command::List { .. }
                    | Command::Open { .. }
                    | Command::Review { .. }
                    | Command::Start { .. }
                    | Command::Changes { .. }
                    | Command::Storage
            ) {
                return Err("forbidden");
            }
            lock(&self.shared.store).library_bundled()?;
        }
        let (name, dir) = location(&scope)?;
        let needs_limits = matches!(
            &cmd,
            Command::Lookup { .. }
                | Command::Start { .. }
                | Command::Gallery { .. }
                | Command::List { cursor: None, .. }
                | Command::Refresh
                | Command::Save { .. }
                | Command::Storage
                | Command::Collect
                | Command::SetLimits { .. }
                | Command::Delete { .. }
                | Command::Restore { .. }
                | Command::Rename { .. }
                | Command::Duplicate { .. }
        );
        let ceiling = if needs_limits {
            let project = match &scope {
                Scope::User | Scope::Bundled => None,
                Scope::Project { root } => Some(Path::new(root).join(".poimen/config.toml")),
            };
            let root = poimen_config::config_root(
                std::env::var_os("XDG_CONFIG_HOME").as_deref(),
                std::env::var_os("HOME").as_deref(),
            )
            .map_err(|_| "invalid_catalog")?;
            Some(
                poimen_config::load(&root, project.as_deref(), self.shared.cfg.owner_uid)
                    .map_err(|_| "invalid_catalog")?
                    .config
                    .flow,
            )
        } else {
            None
        };
        if let Some(config) = ceiling {
            lock(&self.shared.store).library_configure(&name, config)?;
        }
        let scope = name;
        let matches_scope = |p: &Pending| p.scope == scope && p.workspace == workspace;
        let result = match cmd {
            Command::Review {
                options,
                id,
                revision,
                cwd,
                input_revision,
                goal,
                task_uid,
            } => {
                let flow = lock(&self.shared.store).library_flow(&scope, id, revision)?;
                if flow.requires_bindings() {
                    let source = crate::store::flow_origins::FlowOrigin {
                        principal: &self.principal,
                        request: Uuid::now_v7(),
                        scope: &scope,
                        pattern: id,
                        revision,
                        input_revision: &input_revision,
                        fingerprint: String::new(),
                        deadline,
                    };
                    let action = poimen_protocol::coordination::EventRunAction::Start {
                        workspace: workspace.parse().map_err(|_| "invalid_request")?,
                        pattern_name: id.to_string(),
                        flow_json: serde_json::to_string(&flow).map_err(|_| "invalid_graph")?,
                        cwd,
                        goal,
                        task_uid,
                        command_override: options.command_override,
                        no_worktree: options.no_worktree,
                        confirm: false,
                        reviewed_binding: None,
                    };
                    let result = super::super::event_runs::launch::start(
                        self.shared,
                        Some(conn),
                        action,
                        Some(&source),
                    );
                    let plan = result.unwrap_or_else(|(_, message)| serde_json::json!({"ok":false,"preview":true,"diagnostic":message}));
                    return Ok(Reply::FlowLibrary {
                        result: Answer::BindingReview { id, revision, plan },
                    });
                }
                let review = self.review_flow(
                    workspace,
                    &scope,
                    revision,
                    &cwd,
                    &input_revision,
                    &goal,
                    task_uid.as_deref(),
                    &options,
                    &flow,
                )?;
                Answer::Review {
                    fingerprint: review.fingerprint,
                    details: review.details,
                }
            }
            Command::Start {
                options,
                id,
                revision,
                request_id,
                cwd,
                input_revision,
                goal,
                task_uid,
                binding_fingerprint,
            } => {
                let flow = lock(&self.shared.store).library_flow(&scope, id, revision)?;
                let bound = flow.requires_bindings();
                if bound
                    || flow.is_event_driven()
                    || flow.version == poimen_domain::flow::VERSION_V3
                {
                    use crate::store::flow_origins::FlowOrigin;
                    use poimen_protocol::coordination::EventRunAction;
                    self.operator(workspace)?;
                    super::check(deadline)?;
                    if request_id.is_nil()
                        || poimen_domain::bus::validate_request_id(&input_revision).is_err()
                        || scope
                            .strip_prefix("project:")
                            .is_some_and(|root| !Path::new(&cwd).starts_with(root))
                    {
                        return Err("invalid_request");
                    }
                    let fingerprint = crate::controllers::patterns::result_hash(
                        &serde_json::to_string(&(
                            workspace,
                            &scope,
                            id,
                            revision,
                            &cwd,
                            &input_revision,
                            &task_uid,
                            &binding_fingerprint,
                            &options,
                            &goal,
                        ))
                        .map_err(|_| "invalid_request")?,
                    );
                    let source = FlowOrigin {
                        principal: &self.principal,
                        request: request_id,
                        scope: &scope,
                        pattern: id,
                        revision,
                        input_revision: &input_revision,
                        fingerprint,
                        deadline,
                    };
                    let receipt = |store: &crate::Store| {
                        store.flow_start_receipt(&source).map_err(|e| {
                            if e.kind() == std::io::ErrorKind::AlreadyExists {
                                "idempotency_conflict"
                            } else {
                                "storage_error"
                            }
                        })
                    };
                    let prior = receipt(&lock(&self.shared.store))?;
                    let (uid, version) = if let Some(saved) = prior {
                        saved
                    } else {
                        let preview = bound && binding_fingerprint.is_none();
                        if !bound && let Some(expected) = &binding_fingerprint {
                            let review = self.review_flow(
                                workspace,
                                &scope,
                                revision,
                                &cwd,
                                &input_revision,
                                &goal,
                                task_uid.as_deref(),
                                &options,
                                &flow,
                            )?;
                            if &review.fingerprint != expected {
                                return Err("binding_review_changed");
                            }
                        }
                        let action = EventRunAction::Start {
                            workspace: workspace.parse().map_err(|_| "invalid_request")?,
                            pattern_name: id.to_string(),
                            flow_json: serde_json::to_string(&flow).map_err(|_| "invalid_graph")?,
                            cwd,
                            goal,
                            task_uid,
                            command_override: options.command_override,
                            no_worktree: options.no_worktree,
                            confirm: !preview,
                            reviewed_binding: if bound { binding_fingerprint } else { None },
                        };
                        let result = super::super::event_runs::launch::start(
                            self.shared,
                            Some(conn),
                            action,
                            Some(&source),
                        );
                        if preview {
                            let plan = result.unwrap_or_else(|(_, message)| serde_json::json!({"ok":false,"preview":true,"diagnostic":message}));
                            return Ok(Reply::FlowLibrary {
                                result: Answer::BindingReview { id, revision, plan },
                            });
                        }
                        result.map_err(|(code, _)| match code {
                            poimen_protocol::ErrorCode::PermissionDenied if bound => {
                                "binding_review_required"
                            }
                            poimen_protocol::ErrorCode::PermissionDenied => "forbidden",
                            poimen_protocol::ErrorCode::Internal => "storage_error",
                            _ => "invalid_request",
                        })?;
                        receipt(&lock(&self.shared.store))?.ok_or("storage_error")?
                    };
                    return Ok(Reply::FlowLibrary {
                        result: Answer::Started {
                            uid,
                            resource_version: version,
                            generation: 1,
                        },
                    });
                }
                let review = self.review_flow(
                    workspace,
                    &scope,
                    revision,
                    &cwd,
                    &input_revision,
                    &goal,
                    task_uid.as_deref(),
                    &options,
                    &flow,
                )?;
                if binding_fingerprint
                    .as_ref()
                    .is_some_and(|e| e != &review.fingerprint)
                {
                    return Err("binding_review_changed");
                }
                match self.start_pattern(
                    request_id,
                    workspace.into(),
                    cwd,
                    flow,
                    input_revision,
                    review.goal,
                    Some(revision),
                    review.task,
                    deadline,
                )? {
                    Reply::Committed {
                        uid,
                        resource_version,
                        generation,
                    } => Answer::Started {
                        uid,
                        resource_version,
                        generation,
                    },
                    _ => return Err("internal"),
                }
            }
            Command::Begin { edit } => {
                valid_edit(&edit)?;
                let upload = Uuid::now_v7();
                self.library_upload = Some(Pending {
                    id: upload,
                    workspace: workspace.into(),
                    scope: scope.clone(),
                    edit,
                    text: String::new(),
                });
                Answer::Upload { upload, offset: 0 }
            }
            Command::Append {
                upload,
                offset,
                text,
            } => {
                let pending = self
                    .library_upload
                    .as_mut()
                    .filter(|p| p.id == upload && matches_scope(p))
                    .ok_or("not_found")?;
                if pending.text.len() != offset as usize
                    || text.is_empty()
                    || text.len() > CHUNK_BYTES
                    || pending.text.len() + text.len() > poimen_domain::flow::MAX_DOCUMENT_BYTES
                {
                    return Err("invalid_request");
                }
                pending.text.push_str(&text);
                Answer::Upload {
                    upload,
                    offset: pending.text.len() as u32,
                }
            }
            cmd => {
                let mut store = lock(&self.shared.store);
                match cmd {
                    Command::Lookup { name } => {
                        poimen_config::validate_slug(&name).map_err(|_| "invalid_request")?;
                        if !bundled {
                            store.library_flush(&scope, &dir, false)?;
                            store.library_check_files(&scope, &dir, None, Some(&name))?;
                        }
                        Answer::Head {
                            entry: store.library_named(&scope, &name)?.ok_or("not_found")?,
                        }
                    }
                    Command::Storage => store.library_storage(&scope, false)?,
                    Command::Collect => store.library_storage(&scope, true)?,
                    Command::SetLimits {
                        history_days,
                        max_bytes,
                    } => {
                        let config = ceiling.ok_or("invalid_catalog")?;
                        if history_days > config.retention_days
                            || max_bytes > config.artifact_quota_bytes
                        {
                            return Err("invalid_request");
                        }
                        store.library_limits(&scope, history_days, max_bytes)?;
                        store.library_configure(&scope, config)?;
                        store.library_storage(&scope, false)?
                    }
                    Command::Refresh => Answer::Refreshed {
                        files: store.library_refresh(&scope, &dir)?,
                    },
                    Command::Gallery {
                        query,
                        offset,
                        anchor,
                    } => {
                        if !bundled {
                            store.library_discover(&scope, &dir)?;
                        }
                        store.library_gallery(&scope, &query, offset, anchor.as_deref())?
                    }
                    Command::List {
                        query,
                        cursor,
                        limit,
                        deleted,
                    } => {
                        if !bundled {
                            store.library_discover(&scope, &dir)?;
                        }
                        store.library_page(&scope, &query, cursor, limit, deleted)?
                    }
                    Command::Open {
                        id,
                        revision,
                        offset,
                    } => store.library_open(&scope, id, revision, offset)?,
                    Command::Changes { after, limit } => {
                        store.library_changes(&scope, after, limit)?
                    }
                    cmd => {
                        store.library_flush(&scope, &dir, false)?;
                        let entry = match cmd {
                            Command::Save { upload } => {
                                if !self
                                    .library_upload
                                    .as_ref()
                                    .is_some_and(|p| p.id == upload && matches_scope(p))
                                {
                                    return Err("not_found");
                                }
                                let p = self.library_upload.take().ok_or("not_found")?;
                                store.library_check_files(
                                    &scope,
                                    &dir,
                                    p.edit.id,
                                    Some(&p.edit.name),
                                )?;
                                store.library_save(&scope, &p.edit, &p.text)?
                            }
                            Command::Rename { id, base, name } => {
                                store.library_check_files(&scope, &dir, Some(id), Some(&name))?;
                                store.library_change(&scope, id, base, Change::Rename(name))?
                            }
                            Command::Duplicate { id, revision, name } => {
                                store.library_check_files(&scope, &dir, None, Some(&name))?;
                                store.library_change(
                                    &scope,
                                    id,
                                    revision,
                                    Change::Duplicate(name),
                                )?
                            }
                            Command::Delete { id, base } => {
                                store.library_check_files(&scope, &dir, Some(id), None)?;
                                store.library_change(&scope, id, base, Change::Delete)?
                            }
                            Command::Restore { id, base, revision } => {
                                let restored = store.library_revision_name(&scope, id, revision)?;
                                store.library_check_files(
                                    &scope,
                                    &dir,
                                    Some(id),
                                    Some(&restored),
                                )?;
                                store.library_change(&scope, id, base, Change::Restore(revision))?
                            }
                            _ => return Err("invalid_request"),
                        };
                        store.library_flush(&scope, &dir, false)?;
                        Answer::Saved { entry }
                    }
                }
            }
        };
        Ok(Reply::FlowLibrary { result })
    }
}
