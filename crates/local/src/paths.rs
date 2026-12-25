//! Checks shared by local listeners. Never chmod through a symbolic link.
use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs::{self, DirBuilder, File};
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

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

/// The private directory that macOS keeps for each user, without symbolic links. Unlike its temporary
/// directory, the system does not delete old files there, so the sockets of long sessions stay.
pub fn system_user_dir() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let mut path = [0u8; libc::PATH_MAX as usize];
        // SAFETY: the buffer is writable and has the stated size.
        let len = unsafe {
            libc::confstr(
                libc::_CS_DARWIN_USER_DIR,
                path.as_mut_ptr().cast(),
                path.len(),
            )
        };
        let path = CStr::from_bytes_until_nul(&path).ok()?.to_bytes();
        // The length counts the final NUL. A larger one means that the path was cut.
        let whole = !path.is_empty() && len == path.len() + 1;
        whole.then(|| fs::canonicalize(OsStr::from_bytes(path)).ok())?
    }
    #[cfg(not(target_os = "macos"))]
    None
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
    open_beneath(&open_dir(root)?, relative, false)
}

/// Open a real directory, not a link to one.
pub fn open_dir(path: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_NONBLOCK)
        .open(path)
}

pub(crate) fn component(name: &OsStr) -> io::Result<CString> {
    CString::new(name.as_bytes()).map_err(|_| io::ErrorKind::InvalidInput.into())
}

pub(crate) fn open_child(parent: &File, name: &CStr, flags: i32) -> io::Result<File> {
    let flags = flags | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK;
    // SAFETY: name is a single NUL-terminated component, parent is live, and
    // flags never request file creation.
    let fd = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful openat returns a new descriptor owned here.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// The mode, with the file type, and the size of one entry. Never follows it.
pub fn entry_at(dir: &File, name: &OsStr) -> io::Result<(u32, u64)> {
    let name = component(name)?;
    let mut stat = MaybeUninit::<libc::stat>::uninit();
    // SAFETY: dir and name are live, and stat is writable.
    let failed = unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } < 0;
    if failed {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fstatat succeeded and initialized the whole struct.
    let stat = unsafe { stat.assume_init() };
    // The width of st_mode depends on the platform.
    #[allow(clippy::unnecessary_cast)]
    Ok((stat.st_mode as u32, stat.st_size as u64))
}

/// Walk from an open directory to a regular file, or to a directory with
/// `directory`. Then an empty path is the root itself.
pub fn open_beneath(root: &File, relative: &Path, directory: bool) -> io::Result<File> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular file or directory below the root",
        )
    };
    // A fresh description, so that readers do not share a directory offset.
    let mut parent = open_child(root, c".", libc::O_DIRECTORY)?;
    let mut parts = relative.components().peekable();
    while let Some(part) = parts.next() {
        let Component::Normal(name) = part else {
            return Err(invalid());
        };
        if directory || parts.peek().is_some() {
            parent = open_child(&parent, &component(name)?, libc::O_DIRECTORY)?;
            continue;
        }
        // Reject devices and FIFOs before opening. Recheck the opened
        // descriptor below in case the leaf was replaced concurrently.
        if entry_at(&parent, name)?.0 & 0o170000 != 0o100000 {
            return Err(invalid());
        }
        let file = open_child(&parent, &component(name)?, libc::O_NOCTTY)?;
        return if file.metadata()?.is_file() {
            Ok(file)
        } else {
            Err(invalid())
        };
    }
    if directory {
        Ok(parent)
    } else {
        Err(invalid())
    }
}

/// Hand every name except `.` and `..` to `visit` until it returns `false`.
pub fn directory_names(dir: &File, visit: &mut dyn FnMut(OsString) -> bool) -> io::Result<()> {
    struct Stream(*mut libc::DIR);
    impl Drop for Stream {
        fn drop(&mut self) {
            // SAFETY: the stream came from fdopendir and is closed once.
            unsafe { libc::closedir(self.0) };
        }
    }
    fn clear_errno() {
        // SAFETY: both return the address of this thread's own errno.
        #[cfg(target_os = "linux")]
        unsafe {
            *libc::__errno_location() = 0
        };
        #[cfg(target_os = "macos")]
        unsafe {
            *libc::__error() = 0
        };
    }
    let fd = open_child(dir, c".", libc::O_DIRECTORY)?.into_raw_fd();
    // SAFETY: fd is an owned directory descriptor.
    let stream = unsafe { libc::fdopendir(fd) };
    if stream.is_null() {
        let error = io::Error::last_os_error();
        // SAFETY: on failure the descriptor is still ours.
        drop(unsafe { File::from_raw_fd(fd) });
        return Err(error);
    }
    let stream = Stream(stream);
    loop {
        clear_errno();
        // SAFETY: the stream is live and used by this thread only.
        let entry = unsafe { libc::readdir(stream.0) };
        if entry.is_null() {
            let error = io::Error::last_os_error();
            return match error.raw_os_error() {
                Some(0) | None => Ok(()),
                _ => Err(error),
            };
        }
        // SAFETY: d_name is NUL-terminated and valid until the next readdir.
        let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
        if name != b"." && name != b".." && !visit(OsStr::from_bytes(name).to_owned()) {
            return Ok(());
        }
    }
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

#[cfg(all(test, target_os = "macos"))]
mod tests {
    #[test]
    fn the_user_folder_is_private_and_leaves_room_for_a_socket() {
        use std::os::unix::fs::MetadataExt;
        let dir = super::system_user_dir().unwrap();
        assert_eq!(dir.metadata().unwrap().uid(), crate::current_uid());
        // `sun_path` has 104 bytes, with the final NUL.
        let socket = dir.join("poimen/sessions/s999999/holder.sock");
        assert!(socket.as_os_str().len() < 104, "{}", socket.display());
    }
}
