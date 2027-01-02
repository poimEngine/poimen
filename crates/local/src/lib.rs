//! Unix transport authentication. Tokens belong to one listener, not a user profile.
//! Local processes with unrestricted access to the owner's files remain trusted.

pub mod cgroup;
pub mod cleanup;
pub mod command;
pub mod deadline;
pub mod history;
pub mod interfaces;
mod paste;
mod paths;
pub mod process;
mod replace;
mod runtime;
pub mod stop;
pub mod wakeup;
pub use paste::bracketed_paste;
pub use paths::{
    directory_names, ensure_owned_dir, entry_at, open_beneath, open_dir, open_regular_beneath,
    private_lock_file, reject_links, system_user_dir,
};
pub use replace::Target;
pub use runtime::{RuntimeFile, SocketPath};
mod peer;
pub use peer::{
    current_uid, disconnected, peer_lineage, peer_pid, peer_session, process_birth, process_gone,
    wait_client,
};

use poimen_protocol::holder::{HolderRequest, HolderRequestBody};
use poimen_protocol::{FrameError, Request, RequestBody, write_frame};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::path::Path;

#[derive(Serialize, Deserialize)]
pub struct Envelope<T> {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    credential: Option<[u8; 32]>,
    #[serde(flatten)]
    pub request: T,
}

// No Debug or Display implementation: never print these bytes in diagnostics.
pub struct ListenerKey([u8; 32]);

impl ListenerKey {
    /// The caller must have exclusive ownership of the listener path before rotating its key.
    pub fn publish(socket: &Path) -> io::Result<Self> {
        let (key, file) = Self::publish_scoped(socket)?;
        file.persist();
        Ok(key)
    }

    /// Keep publication tied to the listener even if request workers retain the key.
    pub fn publish_scoped(socket: &Path) -> io::Result<(Self, RuntimeFile)> {
        let mut key = [0; 32];
        File::open("/dev/urandom")?.read_exact(&mut key)?;
        let mut file =
            RuntimeFile::create(socket.with_extension(format!("auth.{}", std::process::id())))?;
        file.rotate(socket.with_extension("auth"), &key)?;
        Ok((Self(key), file))
    }

    pub fn accepts<T>(&self, envelope: &Envelope<T>) -> bool {
        envelope.credential.as_ref() == Some(&self.0)
    }
}

fn read_key(stream: &UnixStream) -> io::Result<[u8; 32]> {
    let owner = current_uid();
    peer_session(stream, owner)?;
    let address = stream.peer_addr()?;
    let socket = address
        .as_pathname()
        .ok_or_else(|| io::Error::other("expected named Unix socket"))?;
    let mut file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(socket.with_extension("auth"))?;
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.uid() != owner
        || meta.nlink() != 1
        || meta.mode() & 0o077 != 0
        || meta.len() != 32
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "invalid local credential file",
        ));
    }
    let mut bytes = [0; 32];
    file.read_exact(&mut bytes)?;
    Ok(bytes)
}

pub trait LocalRequest: Serialize {
    fn is_hello(&self) -> bool;
}

impl LocalRequest for Request {
    fn is_hello(&self) -> bool {
        matches!(self.body, RequestBody::Hello { .. })
    }
}
impl LocalRequest for HolderRequest {
    fn is_hello(&self) -> bool {
        matches!(self.body, HolderRequestBody::Hello { .. })
    }
}

/// Only the handshake carries the credential. The endpoint must also belong to us.
pub fn write_request<T: LocalRequest>(
    stream: &mut UnixStream,
    request: &T,
) -> Result<(), FrameError> {
    write_on(stream, &mut &*stream, request)
}

fn write_on<T: LocalRequest>(
    stream: &UnixStream,
    writer: &mut impl Write,
    request: &T,
) -> Result<(), FrameError> {
    if request.is_hello() {
        let credential = Some(read_key(stream).map_err(|e| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("cannot authenticate local endpoint: {e}"),
            )
        })?);
        write_frame(
            writer,
            &Envelope {
                credential,
                request,
            },
        )
    } else {
        write_frame(writer, request)
    }
}

impl LocalRequest for poimen_protocol::v2::Request {
    fn is_hello(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::os::unix::net::UnixListener;

    #[test]
    fn credentials_rotate_and_clients_reject_unsafe_files() {
        let dir = std::env::temp_dir().join(format!("poimen-key-test-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("daemon.sock");
        let auth = path.with_extension("auth");
        let listener = UnixListener::bind(&path).unwrap();
        let mut client = UnixStream::connect(&path).unwrap();
        let key = ListenerKey::publish(&path).unwrap();
        let request = Request {
            id: 1,
            body: RequestBody::Hello { versions: vec![1] },
        };
        write_request(&mut client, &request).unwrap();
        let (mut server, _) = listener.accept().unwrap();
        let envelope: Envelope<Request> = poimen_protocol::read_frame(&mut server).unwrap();
        assert!(key.accepts(&envelope));
        assert!(!ListenerKey::publish(&path).unwrap().accepts(&envelope));
        fs::set_permissions(&auth, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(write_request(&mut client, &request).is_err());
        let target = dir.join("other");
        fs::rename(&auth, &target).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
        symlink(&target, &auth).unwrap();
        assert!(write_request(&mut client, &request).is_err());
        fs::remove_dir_all(dir).unwrap();
    }
}
