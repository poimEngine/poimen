//! Checks shared by local listeners. Never chmod through a symbolic link.
use std::fs::{self, DirBuilder, File};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

/// Ensure `dir` exists as a real directory owned by `owner_uid` with mode `0700`.
pub fn ensure_owned_dir(dir: &Path, owner_uid: u32) -> io::Result<()> {
    if !dir.try_exists()? {
        DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    }
    let handle = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_NONBLOCK)
        .open(dir)?;
    if handle.metadata()?.uid() != owner_uid || owner_uid != crate::current_uid() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("unexpected owner of {}", dir.display()),
        ));
    }
    handle.set_permissions(fs::Permissions::from_mode(0o700))
}

/// Check one managed level before publishing credentials or reconciling sessions.
/// A holder may remove its own metadata concurrently while shutting down.
pub fn reject_links(dir: &Path) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        match fs::symlink_metadata(&path) {
            Ok(m) if m.is_symlink() => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("refusing runtime symlink {}", path.display()),
                ));
            }
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    Ok(())
}
