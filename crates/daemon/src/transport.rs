//! Per-user runtime directory and Unix socket ownership for the daemon.

use std::fs;
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};

/// Effective Unix user id of the current process.
pub fn current_uid() -> io::Result<u32> {
    Ok(poimen_local::current_uid())
}

/// Default per-user daemon runtime directory (`$XDG_RUNTIME_DIR/poimen`). macOS does not set that
/// variable, but it keeps a private directory for each user.
pub fn default_runtime_dir() -> io::Result<PathBuf> {
    let path = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .or_else(poimen_local::system_user_dir)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "XDG_RUNTIME_DIR is not set; pass an explicit runtime directory",
            )
        })?;
    if !path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "XDG_RUNTIME_DIR must be an absolute path",
        ));
    }
    Ok(path.join("poimen"))
}

pub fn socket_path(runtime_dir: &Path) -> PathBuf {
    runtime_dir.join("daemon.sock")
}

pub fn sessions_dir(runtime_dir: &Path) -> PathBuf {
    runtime_dir.join("sessions")
}

pub fn session_dir(runtime_dir: &Path, session: poimen_domain::session::SessionId) -> PathBuf {
    sessions_dir(runtime_dir).join(session.to_string())
}

pub use poimen_local::ensure_owned_dir;

fn prepare_runtime(root: &Path, uid: u32) -> io::Result<()> {
    ensure_owned_dir(root, uid)?;
    poimen_local::reject_links(root)?;
    let sessions = sessions_dir(root);
    ensure_owned_dir(&sessions, uid)?;
    poimen_local::reject_links(&sessions)?;
    for item in fs::read_dir(sessions)? {
        let item = item?;
        if item
            .file_name()
            .to_string_lossy()
            .parse::<poimen_domain::session::SessionId>()
            .is_ok()
            && item.file_type()?.is_dir()
        {
            poimen_local::reject_links(&item.path())?;
        }
    }
    Ok(())
}

/// A bound Unix socket whose cleanup removes ONLY the exact socket inode it created.
pub struct OwnedSocket {
    pub(crate) key: std::sync::Arc<poimen_local::ListenerKey>,
    _auth: poimen_local::RuntimeFile,
    path: poimen_local::SocketPath,
    listener: UnixListener,
}

impl OwnedSocket {
    pub fn bind(runtime_dir: &Path, owner_uid: u32) -> io::Result<Self> {
        prepare_runtime(runtime_dir, owner_uid)?;

        // Serialize the incumbent check, key rotation and bind. UnixListener::bind
        // also starts listening, so a client can send Hello before it returns.
        let startup = poimen_local::private_lock_file(&runtime_dir.join("daemon.bind"))?;
        startup.try_lock().map_err(|error| match error {
            fs::TryLockError::WouldBlock => {
                io::Error::new(io::ErrorKind::AddrInUse, "daemon is starting")
            }
            fs::TryLockError::Error(e) => e,
        })?;
        let bound = Self::bind_locked(runtime_dir, owner_uid);
        // Closing the file is not enough: a child that is being started holds a copy until its exec.
        startup.unlock()?;
        bound
    }

    fn bind_locked(runtime_dir: &Path, owner_uid: u32) -> io::Result<Self> {
        let path = socket_path(runtime_dir);
        match fs::symlink_metadata(&path) {
            Ok(meta) => {
                if !meta.file_type().is_socket() {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!("refusing to replace non-socket path at {}", path.display()),
                    ));
                }
                if meta.uid() != owner_uid {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!(
                            "socket {} is owned by uid {}, expected {owner_uid}",
                            path.display(),
                            meta.uid()
                        ),
                    ));
                }
                match UnixStream::connect(&path) {
                    Ok(_) => {
                        return Err(io::Error::new(
                            io::ErrorKind::AddrInUse,
                            format!("another daemon is already listening on {}", path.display()),
                        ));
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
                        ) =>
                    {
                        fs::remove_file(&path)?;
                    }
                    Err(e) => return Err(e),
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }

        // Only rotate after ruling out a live listener. From the first
        // successful connect, readers must see this generation's key.
        let (key, auth) = poimen_local::ListenerKey::publish_scoped(&path)?;
        let (listener, path) = poimen_local::SocketPath::bind(path)?;
        Ok(Self {
            key: std::sync::Arc::new(key),
            _auth: auth,
            listener,
            path,
        })
    }

    pub fn listener(&self) -> &UnixListener {
        &self.listener
    }

    pub fn path(&self) -> &Path {
        self.path.path()
    }
}
