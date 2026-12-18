//! Per-user runtime directory and Unix socket ownership for the daemon.

use std::fs::{self, DirBuilder};
use std::io;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};

/// Effective Unix user id of the current process (without an OS crate dependency).
pub fn current_uid() -> io::Result<u32> {
    if let Ok(status) = fs::read_to_string("/proc/self/status")
        && let Some(euid) = status
            .lines()
            .find(|l| l.starts_with("Uid:"))
            .and_then(|l| l.split_whitespace().nth(2))
            .and_then(|s| s.parse::<u32>().ok())
    {
        return Ok(euid);
    }
    Ok(fs::metadata("/proc/self")?.uid())
}

/// Default per-user daemon runtime directory (`$XDG_RUNTIME_DIR/poimen`).
pub fn default_runtime_dir() -> io::Result<PathBuf> {
    let base = std::env::var_os("XDG_RUNTIME_DIR").ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "XDG_RUNTIME_DIR is not set; pass an explicit runtime directory",
        )
    })?;
    let path = PathBuf::from(base);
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

/// Ensure `dir` exists as a real directory owned by `owner_uid` with mode `0700`.
pub fn ensure_owned_dir(dir: &Path, owner_uid: u32) -> io::Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("refusing to use symlinked runtime dir {}", dir.display()),
                ));
            }
            if !meta.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("runtime path {} is not a directory", dir.display()),
                ));
            }
            if meta.uid() != owner_uid {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "runtime dir {} is owned by uid {}, expected {owner_uid}",
                        dir.display(),
                        meta.uid()
                    ),
                ));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        }
        Err(e) => return Err(e),
    }
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

/// A bound Unix socket whose cleanup removes ONLY the exact socket inode it created.
pub struct OwnedSocket {
    listener: UnixListener,
    path: PathBuf,
    dev: u64,
    ino: u64,
}

impl OwnedSocket {
    pub fn bind(runtime_dir: &Path, owner_uid: u32) -> io::Result<Self> {
        ensure_owned_dir(runtime_dir, owner_uid)?;
        ensure_owned_dir(&sessions_dir(runtime_dir), owner_uid)?;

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

        let listener = UnixListener::bind(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        let meta = fs::symlink_metadata(&path)?;
        Ok(Self {
            listener,
            path,
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }

    pub fn listener(&self) -> &UnixListener {
        &self.listener
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for OwnedSocket {
    fn drop(&mut self) {
        if let Ok(meta) = fs::symlink_metadata(&self.path)
            && meta.dev() == self.dev
            && meta.ino() == self.ino
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}
