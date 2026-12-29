//! Separate private socketpair for the opt-in client helper. It cannot
//! dispatch local operator requests, including creating or widening a grant.
use super::{Shared, control, lock};
use poimen_protocol::{
    clients::{Answer, FromHelper, Manage, Request, Right, ToHelper},
    read_frame,
    v2::Reply,
    write_frame,
};
use std::io;
use std::net::Shutdown;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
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

fn answer(shared: &Shared, host: &str, endpoint: &str, request: Request) -> Answer {
    match request {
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
                Right::Observe,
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
            while let Ok(FromHelper::Ask {
                id,
                endpoint,
                request,
            }) = read_frame(&mut reader)
            {
                let Some(shared) = weak.upgrade() else { break };
                let answer = answer(&shared, &link.host, &endpoint, request);
                if !link.send(ToHelper::Reply { id, answer }) {
                    break;
                }
            }
            if let Some(shared) = weak.upgrade() {
                *lock(&shared.client_host) = None;
            }
        })?;
    Ok(child)
}
