use crate::json_cli::{CliError, control_error};
use poimen_sdk::{
    ControlClient,
    library::{Command, Cursor, Edit, Format, MAX_PAGE, Scope},
};
use std::{
    path::Path,
    time::{Duration, Instant},
};
use uuid::Uuid;

fn usage() -> CliError {
    CliError::Usage{json:true,message:"poimen library WORKSPACE (--user | --project ROOT) list [QUERY] [--cursor SNAPSHOT ID] [--limit N] [--deleted] | refresh | open ID [REV] | save NAME FILE [ID BASE] | rename ID BASE NAME | duplicate ID REV NAME | delete ID BASE | restore ID BASE REV | changes CURSOR | start ID REV REQUEST_ID CWD INPUT_REV GOAL [--review DIGEST] | stats | collect | limits HISTORY_DAYS MAX_BYTES".into()}
}
fn parse_id(v: &str) -> Result<Uuid, CliError> {
    v.parse().map_err(|_| usage())
}
fn invalid(e: impl ToString) -> CliError {
    CliError::JsonRuntime {
        code: "invalid_request".into(),
        message: e.to_string(),
    }
}
pub(crate) fn run(runtime: &Path, args: &[String]) -> Result<(), CliError> {
    let (workspace, rest) = args.split_first().ok_or_else(usage)?;
    let (scope, rest) = match rest {
        [flag, rest @ ..] if flag == "--user" => (Scope::User, rest),
        [flag, root, rest @ ..] if flag == "--project" => {
            let root = Path::new(root).canonicalize().map_err(invalid)?;
            (
                Scope::Project {
                    root: root.to_str().ok_or_else(usage)?.into(),
                },
                rest,
            )
        }
        _ => return Err(usage()),
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut client = ControlClient::connect_until(&poimen_daemon::socket_path(runtime), deadline)
        .map_err(control_error)?;
    let command = match rest {
        [op, opts @ ..] if op == "list" => list_args(opts)?,
        [
            op,
            id,
            revision,
            request_id,
            cwd,
            input_revision,
            goal,
            rest @ ..,
        ] if op == "start" => {
            let reviewed = match rest {
                [] => None,
                [flag, digest] if flag == "--review" => Some(digest.clone()),
                _ => return Err(usage()),
            };
            Command::Start {
                options: Default::default(),
                id: parse_id(id)?,
                revision: parse_id(revision)?,
                request_id: parse_id(request_id)?,
                cwd: Path::new(cwd)
                    .canonicalize()
                    .map_err(invalid)?
                    .to_str()
                    .ok_or_else(usage)?
                    .to_owned(),
                input_revision: input_revision.clone(),
                goal: goal.clone(),
                task_uid: None,
                binding_fingerprint: reviewed,
            }
        }
        [op] if op == "refresh" => Command::Refresh,
        [op, id, rev @ ..] if op == "open" && rev.len() <= 1 => {
            let (_, source) = client
                .open_flow_until(
                    workspace,
                    &scope,
                    parse_id(id)?,
                    rev.first().map(|r| parse_id(r)).transpose()?,
                    deadline,
                )
                .map_err(control_error)?;
            print!("{source}");
            return Ok(());
        }
        [op, name, file, base @ ..] if op == "save" && (base.is_empty() || base.len() == 2) => {
            let path = Path::new(file);
            let format = match path.extension().and_then(|s| s.to_str()) {
                Some("json") => Format::Json,
                Some("toml") => Format::Toml,
                _ => return Err(usage()),
            };
            use std::io::Read;
            let mut text = String::new();
            std::fs::File::open(path)
                .and_then(|f| {
                    f.take(poimen_domain::flow::MAX_DOCUMENT_BYTES as u64 + 1)
                        .read_to_string(&mut text)
                })
                .map_err(invalid)?;
            let edit = Edit {
                id: base.first().map(|s| parse_id(s)).transpose()?,
                base: base.get(1).map(|s| parse_id(s)).transpose()?,
                name: name.clone(),
                format,
                tags: vec![],
            };
            let entry = client
                .save_flow_until(workspace, &scope, edit, &text, deadline)
                .map_err(control_error)?;
            println!("{}", serde_json::to_string(&entry).map_err(invalid)?);
            return Ok(());
        }
        [op, id, base, name] if op == "rename" => Command::Rename {
            id: parse_id(id)?,
            base: parse_id(base)?,
            name: name.clone(),
        },
        [op, id, rev, name] if op == "duplicate" => Command::Duplicate {
            id: parse_id(id)?,
            revision: parse_id(rev)?,
            name: name.clone(),
        },
        [op, id, base] if op == "delete" => Command::Delete {
            id: parse_id(id)?,
            base: parse_id(base)?,
        },
        [op, id, base, rev] if op == "restore" => Command::Restore {
            id: parse_id(id)?,
            base: parse_id(base)?,
            revision: parse_id(rev)?,
        },
        [op, after] if op == "changes" => Command::Changes {
            after: after.parse().map_err(invalid)?,
            limit: MAX_PAGE as u8,
        },
        [op, days, bytes] if op == "limits" => Command::SetLimits {
            history_days: days.parse().map_err(invalid)?,
            max_bytes: bytes.parse().map_err(invalid)?,
        },
        [op] if op == "stats" => Command::Storage,
        [op] if op == "collect" => Command::Collect,
        _ => return Err(usage()),
    };
    let answer = client
        .library_until(workspace, &scope, command, deadline)
        .map_err(control_error)?;
    println!("{}", serde_json::to_string(&answer).map_err(invalid)?);
    Ok(())
}

fn list_args(args: &[String]) -> Result<Command, CliError> {
    let mut args = args.iter();
    let mut query = None;
    let mut cursor = None;
    let mut limit = MAX_PAGE as u8;
    let mut deleted = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--deleted" => deleted = true,
            "--limit" => {
                limit = args.next().ok_or_else(usage)?.parse().map_err(invalid)?;
                if !(1..=MAX_PAGE as u8).contains(&limit) {
                    return Err(usage());
                }
            }
            "--cursor" => {
                let snapshot = args.next().ok_or_else(usage)?.parse().map_err(invalid)?;
                let after = parse_id(args.next().ok_or_else(usage)?)?;
                cursor = Some(Cursor { snapshot, after });
            }
            word if !word.starts_with("--") && query.is_none() => query = Some(word.to_owned()),
            _ => return Err(usage()),
        }
    }
    Ok(Command::List {
        query: query.unwrap_or_default(),
        cursor,
        limit,
        deleted,
    })
}

/// Existing offline pattern commands also participate in CAS when a workspace is running.
pub(crate) struct PatternWriter {
    client: ControlClient,
    workspace: String,
    scope: Scope,
    deadline: Instant,
}

impl PatternWriter {
    pub(crate) fn connect(
        runtime: &Path,
        project: &Path,
        scope: poimen_config::patterns::PatternScope,
    ) -> Result<Option<Self>, CliError> {
        if runtime.as_os_str().is_empty() {
            return Ok(None);
        }
        let socket = poimen_daemon::socket_path(runtime);
        if !socket.try_exists().map_err(invalid)? {
            return Ok(None);
        }
        let workspace = match std::env::var("POIMEN_WORKSPACE_ID") {
            Ok(w) => w,
            Err(_) => {
                use poimen_protocol::{RequestBody, ResponseBody};
                let mut topology = crate::json_cli::connect_daemon(runtime)?;
                let mut cursor = None;
                let mut ws = None;
                loop {
                    let reply = topology
                        .call(RequestBody::ListTopology { cursor })
                        .map_err(invalid)?;
                    let ResponseBody::Topology { entries, next } = reply else {
                        return Err(invalid("could not read workspace directory"));
                    };
                    for entry in entries {
                        if ws
                            .replace(entry.workspace)
                            .is_some_and(|id| id != entry.workspace)
                        {
                            return Err(invalid(
                                "select a workspace with poimen library WORKSPACE",
                            ));
                        }
                    }
                    let Some(next) = next else { break };
                    cursor = Some(next);
                }
                let Some(ws) = ws else { return Ok(None) };
                ws.to_string()
            }
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        let client = ControlClient::connect_until(&socket, deadline).map_err(control_error)?;
        let scope = match scope {
            poimen_config::patterns::PatternScope::User => Scope::User,
            poimen_config::patterns::PatternScope::Project => Scope::Project {
                root: project
                    .canonicalize()
                    .map_err(invalid)?
                    .to_str()
                    .ok_or_else(usage)?
                    .to_string(),
            },
        };
        Ok(Some(Self {
            client,
            workspace,
            scope,
            deadline,
        }))
    }

    fn head(&mut self, name: &str) -> Result<Option<poimen_sdk::library::Entry>, CliError> {
        use poimen_sdk::library::Answer;
        let mut cursor = None;
        loop {
            let answer = self
                .client
                .library_until(
                    &self.workspace,
                    &self.scope,
                    Command::List {
                        query: name.into(),
                        limit: MAX_PAGE as u8,
                        deleted: false,
                        cursor,
                    },
                    self.deadline,
                )
                .map_err(control_error)?;
            let Answer::Page { entries, next, .. } = answer else {
                return Err(invalid("unexpected library response"));
            };
            if let Some(entry) = entries.into_iter().find(|e| e.name == name) {
                return Ok(Some(entry));
            }
            if next.is_none() {
                return Ok(None);
            }
            cursor = next;
        }
    }

    pub(crate) fn save(
        &mut self,
        name: &str,
        source: &str,
        overwrite: bool,
    ) -> Result<(), CliError> {
        let head = self.head(name)?;
        if head.is_some() && !overwrite {
            return Err(CliError::JsonRuntime {
                code: "name_conflict".into(),
                message: format!("pattern {name} already exists"),
            });
        }
        let edit = Edit {
            id: head.as_ref().map(|e| e.id),
            base: head.as_ref().map(|e| e.revision),
            name: name.into(),
            format: Format::Toml,
            tags: head.map(|e| e.tags).unwrap_or_default(),
        };
        self.client
            .save_flow_until(&self.workspace, &self.scope, edit, source, self.deadline)
            .map_err(control_error)?;
        Ok(())
    }

    pub(crate) fn delete(&mut self, name: &str) -> Result<Format, CliError> {
        let head = self
            .head(name)?
            .ok_or_else(|| invalid(format!("pattern {name} does not exist in this scope")))?;
        self.client
            .library_until(
                &self.workspace,
                &self.scope,
                Command::Delete {
                    id: head.id,
                    base: head.revision,
                },
                self.deadline,
            )
            .map_err(control_error)?;
        Ok(head.format)
    }
}
