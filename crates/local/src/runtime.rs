//! Lifetime of entries created inside a caller-owned private runtime.
//! An older listener may finish after a replacement has started.
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};

fn matches(path: &Path, dev: u64, ino: u64) -> bool {
    path.symlink_metadata()
        .is_ok_and(|m| (m.dev(), m.ino()) == (dev, ino))
}

/// Pin a private file's inode from exclusive creation through publication.
/// Dropping the handle removes only its own entry, including on early return.
#[must_use]
pub struct RuntimeFile {
    file: File,
    path: Option<PathBuf>,
}

impl RuntimeFile {
    pub fn create(path: PathBuf) -> io::Result<Self> {
        let file = File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        let owned = Self {
            file,
            path: Some(path),
        };
        owned
            .file
            .set_permissions(fs::Permissions::from_mode(0o600))?;
        Ok(owned)
    }

    pub(crate) fn persist(mut self) {
        self.path = None;
    }

    fn original(&self) -> io::Result<&Path> {
        let path = self
            .path
            .as_deref()
            .ok_or_else(|| io::Error::other("runtime file retained"))?;
        let m = self.file.metadata()?;
        if !matches(path, m.dev(), m.ino()) {
            return Err(io::Error::other("runtime entry changed during publication"));
        }
        Ok(path)
    }

    /// The caller has excluded the preceding listener before rotating its key.
    pub(crate) fn rotate(&mut self, to: PathBuf, data: &[u8]) -> io::Result<()> {
        self.file.write_all(data)?;
        fs::rename(self.original()?, &to)?;
        self.path = Some(to);
        Ok(())
    }

    /// Publish complete metadata without replacing another session's file.
    pub fn publish_new(&mut self, to: PathBuf, data: &[u8]) -> io::Result<()> {
        self.file.write_all(data)?;
        self.file.sync_all()?;
        let tmp = self.original()?;
        fs::hard_link(tmp, &to)?;
        if let Err(e) = fs::remove_file(tmp) {
            let m = self.file.metadata()?;
            if matches(&to, m.dev(), m.ino()) {
                let _ = fs::remove_file(to);
            }
            return Err(e);
        }
        self.path = Some(to);
        Ok(())
    }
}

impl Drop for RuntimeFile {
    fn drop(&mut self) {
        if self.path.is_some()
            && let Ok(path) = self.original()
        {
            let _ = fs::remove_file(path);
        }
    }
}

/// Keep this guard until the listener stops accepting new connections.
#[must_use]
pub struct SocketPath {
    path: PathBuf,
    dev: u64,
    ino: u64,
}

impl SocketPath {
    pub fn bind(path: PathBuf) -> io::Result<(UnixListener, Self)> {
        let listener = UnixListener::bind(&path)?;
        let m = path.symlink_metadata()?;
        if !m.file_type().is_socket() {
            return Err(io::Error::other("listener path changed during bind"));
        }
        let guard = Self {
            path,
            dev: m.dev(),
            ino: m.ino(),
        };
        fs::set_permissions(&guard.path, fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        Ok((listener, guard))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for SocketPath {
    fn drop(&mut self) {
        if self
            .path
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_socket() && m.dev() == self.dev && m.ino() == self.ino)
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}
