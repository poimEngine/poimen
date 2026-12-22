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

/// Open a regular file below a worktree without traversing any symbolic
/// links. Keep each parent open until its child is acquired so renames do
/// not redirect a later path lookup through an unchecked ancestor.
pub fn open_regular_beneath(root: &Path, relative: &Path) -> io::Result<File> {
    use std::ffi::CString;
    use std::mem::MaybeUninit;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Component;

    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular file below the worktree",
        )
    };
    let mut parent = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_NONBLOCK)
        .open(root)?;
    let mut parts = relative.components().peekable();
    while let Some(part) = parts.next() {
        let Component::Normal(name) = part else {
            return Err(invalid());
        };
        let name = CString::new(name.as_bytes()).map_err(|_| invalid())?;
        let mut flags =
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY;
        let leaf = parts.peek().is_none();
        if leaf {
            // Reject devices and FIFOs before opening. Recheck the opened
            // descriptor below in case the leaf was replaced concurrently.
            let mut stat = MaybeUninit::<libc::stat>::uninit();
            // SAFETY: parent and name are live, and stat is writable.
            if unsafe {
                libc::fstatat(
                    parent.as_raw_fd(),
                    name.as_ptr(),
                    stat.as_mut_ptr(),
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            } < 0
            {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: fstatat succeeded and initialized the whole struct.
            if unsafe { stat.assume_init() }.st_mode & libc::S_IFMT != libc::S_IFREG {
                return Err(invalid());
            }
        } else {
            flags |= libc::O_DIRECTORY;
        }
        // SAFETY: name is a single NUL-terminated component, parent is
        // live, and flags never request file creation.
        let fd = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a successful openat returns a new descriptor owned here.
        let child = unsafe { File::from_raw_fd(fd) };
        if leaf {
            return if child.metadata()?.is_file() {
                Ok(child)
            } else {
                Err(invalid())
            };
        }
        parent = child;
    }
    Err(invalid())
}

/// Open a user-owned advisory lock without following a link or blocking on a FIFO.
/// The caller verifies the private runtime directory before using this path.
pub fn private_lock_file(path: &Path) -> io::Result<File> {
    let safe = |meta: &fs::Metadata| {
        meta.is_file()
            && meta.uid() == crate::current_uid()
            && meta.mode() & 0o777 == 0o600
            && meta.nlink() == 1
    };
    match path.symlink_metadata() {
        Ok(meta) if !safe(&meta) => return Err(io::Error::other("unsafe lock file")),
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)?;
    if !safe(&file.metadata()?) {
        return Err(io::Error::other("unsafe lock file"));
    }
    Ok(file)
}
