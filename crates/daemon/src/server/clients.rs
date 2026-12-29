//! Separate private socketpair for the opt-in client helper. It cannot
//! dispatch local operator requests, including creating or widening a grant.
use super::{Shared, control, lock};
use poimen_protocol::{
    clients::{Answer, FromHelper, Manage, Request, Right, ToHelper},
    read_frame,
    v2::{Operation, Reply},
    write_frame,
};
use serde_json::Value;
use std::collections::{HashMap, hash_map::Entry};
use std::io;
use std::net::Shutdown;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(u64::MAX, |d| d.as_millis() as u64)
}

#[derive(Clone)]
pub(super) struct Link {
    host: String,
    socket: Arc<Mutex<UnixStream>>,
}

impl Link {
    fn send(&self, reply: ToHelper) -> bool {
        let mut socket = lock(&self.socket);
        let reply = match reply {
            // A reply too large for one frame must not cut every other client.
            ToHelper::Reply { id, answer } if too_large(&answer) => ToHelper::Reply {
                id,
                answer: Answer::Result {
                    result: Box::new(control::error("frame_too_large")),
                },
            },
            other => other,
        };
        if write_frame(&mut *socket, &reply).is_err() {
            // A stuck helper must lose its connections on revocation.
            let _ = socket.shutdown(Shutdown::Both);
            return false;
        }
        true
    }
}

pub(super) fn manage(
    shared: &Shared,
    workspace: String,
    command: Manage,
) -> Result<Reply, &'static str> {
    let link = lock(&shared.client_host).clone();
    let host = link.as_ref().map(|l| l.host.clone());
    let revoke = matches!(command, Manage::Revoke { .. });
    let entries = lock(&shared.store).manage_client(&workspace, host.as_deref(), command, now())?;
    if revoke && let Some(link) = link {
        link.send(ToHelper::Disconnect(entries[0].endpoint.clone()));
    }
    Ok(Reply::Clients {
        workspace,
        host,
        entries,
    })
}

fn too_large(answer: &Answer) -> bool {
    serde_json::to_vec(answer).map_or(true, |b| b.len() + 64 > poimen_protocol::MAX_FRAME_LEN)
}

/// The rights an operation needs. Anything not listed is refused, including
/// client management: a client never grants what it holds.
fn needs(op: &Operation) -> Option<&'static [Right]> {
    use Operation as O;
    use Right::*;
    Some(match op {
        O::ThreadGet { .. }
        | O::ThreadList { .. }
        | O::ThreadRead { .. }
        | O::ThreadUsage { .. }
        | O::ThreadCheckpoints { .. }
        | O::ThreadDiff { .. }
        | O::ThreadRequests { .. }
        | O::ThreadAccess { .. }
        // Pull with a cursor: a slow client only falls behind, and an expired
        // cursor tells it to list again.
        | O::ListResources { .. }
        | O::GetResource { .. }
        | O::Watch { .. }
        | O::CancelWatch { .. }
        | O::AttentionRead { .. } => &[Observe],
        // A new thread picks any folder of the host, which only an admin may do.
        // Choosing its permission mode is also an approval.
        O::ThreadCreate { mode: Some(_), .. } => &[Converse, Approve, Admin],
        O::ThreadCreate { .. } => &[Converse, Admin],
        O::ThreadAnswer { .. } | O::ThreadSetMode { .. } => &[Approve],
        O::ThreadFork { .. }
        | O::ThreadSend { .. }
        | O::ThreadQueue { .. }
        | O::ThreadSteer { .. }
        | O::ThreadInterrupt { .. }
        | O::ThreadMessageEdit { .. }
        | O::ThreadMessageRemove { .. }
        | O::ThreadQueueClear { .. }
        | O::ThreadQueueResume { .. }
        | O::ThreadRename { .. }
        | O::ThreadClose { .. }
        | O::ThreadContinue { .. }
        | O::ThreadHandoff { .. } => &[Converse],
        O::ThreadRestore { .. }
        | O::FilesOpen { .. }
        | O::FilesList { .. }
        | O::FilesFind { .. }
        | O::FilesRead { .. }
        | O::FilesSave { .. } => &[Files],
        O::GitOpen { .. }
        | O::GitStatus { .. }
        | O::GitDiff { .. }
        | O::GitStage { .. }
        | O::GitUnstage { .. }
        | O::GitCommit { .. }
        | O::GitCommitStatus { .. }
        | O::GitCommitCancel { .. } => &[Git],
        O::ThreadDelete { .. } => &[Admin],
        _ => return None,
    })
}

/// Every allowed operation names the grant's workspace, directly or in its
/// selector, or a thread in it.
/// A thread list without a workspace is narrowed to it.
fn in_workspace(shared: &Shared, op: &mut Value, workspace: &str) -> bool {
    let Some(fields) = op.as_object_mut() else {
        return false;
    };
    if fields.get("method").and_then(Value::as_str) == Some("thread_list")
        && fields.get("workspace").is_none_or(Value::is_null)
    {
        fields.insert("workspace".into(), workspace.into());
    }
    if let Some(named) = fields
        .get("workspace")
        .or_else(|| fields.get("selector").and_then(|s| s.get("workspace")))
    {
        return named.as_str() == Some(workspace);
    }
    let Some(thread) = fields
        .get("thread")
        .and_then(Value::as_str)
        .and_then(|t| t.parse::<uuid::Uuid>().ok())
    else {
        return false;
    };
    lock(&shared.store)
        .thread(thread)
        .is_ok_and(|t| t.resource.workspace == workspace)
}

/// Each call is checked again when it runs, so a revoked or expired grant
/// stops the calls already queued.
fn call(
    shared: &Shared,
    host: &str,
    endpoint: &str,
    workspace: &str,
    mut op: Value,
) -> Result<Operation, &'static str> {
    if op.get("method").and_then(Value::as_str).is_none() {
        return Err("invalid_request");
    }
    if !in_workspace(shared, &mut op, workspace) {
        return Err("client_forbidden");
    }
    let op: Operation = serde_json::from_value(op).map_err(|_| "invalid_request")?;
    let rights = needs(&op).ok_or("client_forbidden")?;
    lock(&shared.store)
        .authorize_client(host, endpoint, workspace, rights, now())
        .map_err(|_| "client_forbidden")?;
    Ok(op)
}

struct Job {
    endpoint: String,
    workspace: String,
    operation: Value,
    timeout_ms: u64,
}

/// One worker per connection keeps its pages and runs its calls in order.
struct Worker {
    jobs: SyncSender<Job>,
    // Dropping it ends a call that waits for this client.
    _alive: UnixStream,
}

fn worker(weak: Weak<Shared>, link: Link, id: u64) -> io::Result<Worker> {
    let (conn, alive) = UnixStream::pair()?;
    let (jobs, queue) = sync_channel::<Job>(1);
    std::thread::Builder::new()
        .name("client-call".into())
        .spawn(move || {
            let Some(shared) = weak.upgrade() else { return };
            let mut session = control::Client::new(&shared);
            while let Ok(job) = queue.recv() {
                let result = match call(
                    &shared,
                    &link.host,
                    &job.endpoint,
                    &job.workspace,
                    job.operation,
                ) {
                    Ok(op) => session.call(&conn, job.timeout_ms, op),
                    Err(code) => control::error(code),
                };
                let answer = Answer::Result {
                    result: Box::new(result),
                };
                if !link.send(ToHelper::Reply { id, answer }) {
                    break;
                }
            }
        })?;
    Ok(Worker {
        jobs,
        _alive: alive,
    })
}

fn answer(shared: &Shared, host: &str, endpoint: &str, request: Request) -> Answer {
    match request {
        Request::Call { .. } => Answer::Denied,
        Request::Pair { code } => lock(&shared.store)
            .pair_client(host, endpoint, &code, now())
            .unwrap_or(Answer::Denied),
        Request::Watch { workspace } => {
            let Ok(id) = workspace.parse::<poimen_domain::topology::WorkspaceId>() else {
                return Answer::Denied;
            };
            if !lock(&shared.registry)
                .topology
                .workspaces()
                .contains_key(&id)
            {
                return Answer::Denied;
            }
            match lock(&shared.store).authorize_client(
                host,
                endpoint,
                &workspace,
                &[Right::Observe],
                now(),
            ) {
                Ok(grant) => Answer::Granted { grant },
                Err(_) => Answer::Denied,
            }
        }
    }
}

pub(super) struct Helper(Child);
impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub(super) fn start(shared: &Arc<Shared>) -> Option<Helper> {
    let mesh = control::user_config(shared.cfg.owner_uid)?.mesh;
    let bind = mesh.client_bind.as_deref()?;
    match launch(shared, bind, &mesh) {
        Ok(helper) => Some(helper),
        Err(_) => {
            eprintln!("poimen: client listener unavailable");
            None
        }
    }
}

fn launch(shared: &Arc<Shared>, bind: &str, mesh: &poimen_config::Mesh) -> io::Result<Helper> {
    let helper = crate::find_helper().ok_or_else(|| io::Error::other("missing helper"))?;
    let key = crate::netd_client::state_dir()?.join("client-host.key");
    let (mut reader, child) = UnixStream::pair()?;
    let sender = reader.try_clone()?;
    sender.set_write_timeout(Some(Duration::from_secs(1)))?;
    let child = Helper(
        Command::new(helper)
            .arg("clients")
            .arg(&key)
            .arg(bind)
            .arg(mesh.relay_ca.as_deref().unwrap_or_default())
            .args(&mesh.relays)
            .stdin(Stdio::from(OwnedFd::from(child)))
            .stdout(Stdio::null())
            .spawn()?,
    );
    let weak = Arc::downgrade(shared);
    std::thread::Builder::new()
        .name("client-access".into())
        .spawn(move || {
            let Ok(FromHelper::Ready(host)) = read_frame(&mut reader) else {
                return;
            };
            let link = Link {
                host,
                socket: Arc::new(Mutex::new(sender)),
            };
            if let Some(shared) = weak.upgrade() {
                *lock(&shared.client_host) = Some(link.clone());
            }
            let mut workers = HashMap::<u64, Worker>::new();
            while let Ok(message) = read_frame(&mut reader) {
                let Some(shared) = weak.upgrade() else { break };
                let (id, endpoint, request) = match message {
                    FromHelper::Ask {
                        id,
                        endpoint,
                        request,
                    } => (id, endpoint, request),
                    FromHelper::Gone(id) => {
                        workers.remove(&id);
                        continue;
                    }
                    FromHelper::Ready(_) => break,
                };
                let Request::Call {
                    workspace,
                    operation,
                    timeout_ms,
                } = request
                else {
                    let answer = answer(&shared, &link.host, &endpoint, request);
                    if !link.send(ToHelper::Reply { id, answer }) {
                        break;
                    }
                    continue;
                };
                let worker = match workers.entry(id) {
                    Entry::Occupied(e) => e.into_mut(),
                    Entry::Vacant(e) => match worker(weak.clone(), link.clone(), id) {
                        Ok(w) => e.insert(w),
                        Err(_) => break,
                    },
                };
                let job = Job {
                    endpoint,
                    workspace,
                    operation,
                    timeout_ms,
                };
                // The helper sends one call at a time per connection.
                if worker.jobs.try_send(job).is_err() {
                    workers.remove(&id);
                    let answer = Answer::Result {
                        result: Box::new(control::error("client_busy")),
                    };
                    if !link.send(ToHelper::Reply { id, answer }) {
                        break;
                    }
                }
            }
            if let Some(shared) = weak.upgrade() {
                *lock(&shared.client_host) = None;
            }
        })?;
    Ok(child)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn op(json: &str) -> Operation {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn rights_are_per_operation_and_management_is_never_remote() {
        let thread = r#""thread":"00000000-0000-0000-0000-000000000000""#;
        let create =
            r#""workspace":"w1","request_id":"00000000-0000-0000-0000-000000000000","cwd":".""#;
        assert_eq!(
            needs(&op(&format!(
                r#"{{"method":"thread_read",{thread},"after":0,"wait_ms":0}}"#
            ))),
            Some(&[Right::Observe][..])
        );
        assert_eq!(
            needs(&op(&format!(r#"{{"method":"thread_create",{create}}}"#))),
            Some(&[Right::Converse, Right::Admin][..])
        );
        assert_eq!(
            needs(&op(&format!(
                r#"{{"method":"thread_create",{create},"mode":"full"}}"#
            ))),
            Some(&[Right::Converse, Right::Approve, Right::Admin][..])
        );
        assert_eq!(
            needs(&op(&format!(r#"{{"method":"thread_delete",{thread}}}"#))),
            Some(&[Right::Admin][..])
        );
        assert_eq!(
            needs(&op(
                r#"{"method":"watch","selector":{"workspace":"w1"},"cursor":"","watch_id":"00000000-0000-0000-0000-000000000000","wait_ms":0}"#
            )),
            Some(&[Right::Observe][..])
        );
        // Reading a notice is part of following the threads.
        assert_eq!(
            needs(&op(
                r#"{"method":"attention_read","workspace":"w1","uid":"00000000-0000-0000-0000-000000000000"}"#
            )),
            Some(&[Right::Observe][..])
        );
        assert_eq!(
            needs(&op(
                r#"{"method":"client_manage","workspace":"w1","command":{"action":"list"}}"#
            )),
            None
        );
    }
}
