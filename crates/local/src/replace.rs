//! Replace a file in one step, so readers see the old bytes or the new ones.
use crate::paths::{component, open_beneath, open_child};
use std::ffi::CString;
use std::fs::{File, Metadata, Permissions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{MetadataExt, PermissionsExt, fchown};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT: AtomicU64 = AtomicU64::new(0);

/// A file held open together with its directory, ready to be replaced.
pub struct Target {
    dir: File,
    name: CString,
    file: File,
    seen: Metadata,
}

/// The new content beside the target. Dropping it removes it.
struct Draft<'a> {
    dir: &'a File,
    name: CString,
    file: File,
}
impl Drop for Draft<'_> {
    fn drop(&mut self) {
        // SAFETY: dir and name are live. After the rename nothing has this name.
        unsafe { libc::unlinkat(self.dir.as_raw_fd(), self.name.as_ptr(), 0) };
    }
}

fn check(result: libc::c_int) -> io::Result<()> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn unsupported(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, why)
}

/// Everything that changes when someone else writes or replaces the file.
fn stamp(m: &Metadata) -> [i64; 7] {
    [
        m.dev() as i64,
        m.ino() as i64,
        m.size() as i64,
        m.mtime(),
        m.mtime_nsec(),
        m.ctime(),
        m.ctime_nsec(),
    ]
}

impl Target {
    /// Open a file that its user may write. Never follows a link. A file with
    /// more hard links is refused: a replacement would leave the others behind.
    pub fn open(root: &File, relative: &Path) -> io::Result<Self> {
        let name = component(relative.file_name().ok_or(io::ErrorKind::InvalidInput)?)?;
        let parent = relative.parent().unwrap_or(Path::new(""));
        let dir = open_beneath(root, parent, true)?;
        // Checks the type before opening, so a FIFO is not touched.
        open_beneath(
            &dir,
            Path::new(relative.file_name().unwrap_or_default()),
            false,
        )?;
        // Renaming needs no permission on the file. Ask for it here instead.
        let file = open_child(&dir, &name, libc::O_RDWR | libc::O_NOCTTY)?;
        let seen = file.metadata()?;
        if !seen.is_file() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        if seen.nlink() != 1 {
            return Err(unsupported("the file has several hard links"));
        }
        Ok(Self {
            dir,
            name,
            file,
            seen,
        })
    }

    /// At most `limit` bytes of the current content.
    pub fn read(&self, limit: u64) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        (&self.file).take(limit).read_to_end(&mut bytes)?;
        Ok(bytes)
    }

    /// Returns `false`, and changes nothing, if the file is no longer the one
    /// that was opened. A write between that last look and the rename is lost.
    pub fn replace(self, bytes: &[u8]) -> io::Result<bool> {
        let draft = self.draft()?;
        (&draft.file).write_all(bytes)?;
        self.copy_metadata(&draft.file)?;
        draft.file.sync_all()?;
        let now = match open_child(&self.dir, &self.name, libc::O_NOCTTY) {
            Ok(file) => file.metadata()?,
            Err(_) => return Ok(false),
        };
        if stamp(&now) != stamp(&self.seen) {
            return Ok(false);
        }
        let dir = self.dir.as_raw_fd();
        // SAFETY: dir and both names are live.
        check(unsafe { libc::renameat(dir, draft.name.as_ptr(), dir, self.name.as_ptr()) })?;
        // The new file is in place. A failed flush here only risks that a power
        // cut brings the old one back, so it is not reported as a failed save.
        let _ = self.dir.sync_all();
        Ok(true)
    }

    fn draft(&self) -> io::Result<Draft<'_>> {
        loop {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let name = CString::new(format!(".poimen-save-{}-{n}.tmp", std::process::id()))?;
            let flags =
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
            let mode: libc::c_uint = 0o600;
            // SAFETY: dir and name are live, and O_CREAT gets its mode.
            let fd = unsafe { libc::openat(self.dir.as_raw_fd(), name.as_ptr(), flags, mode) };
            if fd >= 0 {
                return Ok(Draft {
                    dir: &self.dir,
                    name,
                    // SAFETY: a successful openat returns a descriptor we own.
                    file: unsafe { File::from_raw_fd(fd) },
                });
            }
            let error = io::Error::last_os_error();
            // Left by a daemon that was killed while saving.
            if error.kind() != io::ErrorKind::AlreadyExists {
                return Err(error);
            }
        }
    }

    fn copy_metadata(&self, to: &File) -> io::Result<()> {
        let new = to.metadata()?;
        if (new.uid(), new.gid()) != (self.seen.uid(), self.seen.gid()) {
            fchown(to, Some(self.seen.uid()), Some(self.seen.gid()))
                .map_err(|_| unsupported("the owner of the file cannot be kept"))?;
        }
        copy_attributes(&self.file, to)
            .map_err(|_| unsupported("the attributes of the file cannot be kept"))?;
        // Last: changing the owner clears set-ID bits.
        to.set_permissions(Permissions::from_mode(self.seen.mode() & 0o7777))
    }
}

/// Access lists and user attributes. The kernel labels the new file itself.
#[cfg(target_os = "linux")]
fn copy_attributes(from: &File, to: &File) -> io::Result<()> {
    fn sized(mut call: impl FnMut(*mut libc::c_void, usize) -> isize) -> io::Result<Vec<u8>> {
        // The kernel's own limit for one value and for the list of names.
        let mut buffer = vec![0u8; 64 * 1024];
        let len = call(buffer.as_mut_ptr().cast(), buffer.len());
        if len < 0 {
            return Err(io::Error::last_os_error());
        }
        buffer.truncate(len as usize);
        Ok(buffer)
    }
    let (from, to) = (from.as_raw_fd(), to.as_raw_fd());
    // SAFETY: the buffer is writable for the given length.
    let names = match sized(|p, n| unsafe { libc::flistxattr(from, p.cast(), n) }) {
        Err(e) if e.raw_os_error() == Some(libc::EOPNOTSUPP) => return Ok(()),
        names => names?,
    };
    for name in names.split_inclusive(|&b| b == 0) {
        let name =
            std::ffi::CStr::from_bytes_with_nul(name).map_err(|_| io::ErrorKind::InvalidData)?;
        if name.to_bytes().starts_with(b"security.") {
            continue;
        }
        // SAFETY: name is NUL-terminated, and the buffer is writable.
        let value = sized(|p, n| unsafe { libc::fgetxattr(from, name.as_ptr(), p, n) })?;
        // SAFETY: name and value are live for the given length.
        check(unsafe {
            libc::fsetxattr(to, name.as_ptr(), value.as_ptr().cast(), value.len(), 0)
        })?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn copy_attributes(from: &File, to: &File) -> io::Result<()> {
    let flags = libc::COPYFILE_ACL | libc::COPYFILE_XATTR;
    // SAFETY: both descriptors are open, and a null state is allowed.
    check(unsafe {
        libc::fcopyfile(
            from.as_raw_fd(),
            to.as_raw_fd(),
            std::ptr::null_mut(),
            flags,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::open_dir;
    use std::fs;

    #[test]
    fn a_replacement_keeps_the_mode_and_yields_to_another_writer() {
        let dir = std::env::temp_dir().join(format!("replace-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("script");
        fs::write(&path, "old").unwrap();
        fs::set_permissions(&path, Permissions::from_mode(0o751)).unwrap();
        // Not every temporary file system has user attributes.
        #[cfg(target_os = "linux")]
        let tagged = {
            let file = File::open(&path).unwrap();
            // SAFETY: the name and the four bytes are live.
            0 == unsafe {
                libc::fsetxattr(
                    file.as_raw_fd(),
                    c"user.tag".as_ptr(),
                    c"kept".as_ptr().cast(),
                    4,
                    0,
                )
            }
        };
        let root = open_dir(&dir).unwrap();
        let open = || Target::open(&root, Path::new("script"));

        assert!(open().unwrap().replace(b"new").unwrap());
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o7777, 0o751);
        #[cfg(target_os = "linux")]
        if tagged {
            let file = File::open(&path).unwrap();
            let mut value = [0u8; 8];
            // SAFETY: the name is live and the buffer is writable.
            let len = unsafe {
                libc::fgetxattr(
                    file.as_raw_fd(),
                    c"user.tag".as_ptr(),
                    value.as_mut_ptr().cast(),
                    value.len(),
                )
            };
            assert_eq!((len, &value[..4]), (4, &b"kept"[..]));
        }

        // Same size, so only the times and the inode can tell.
        let target = open().unwrap();
        fs::write(&path, "two").unwrap();
        assert!(!target.replace(b"mine").unwrap());
        let target = open().unwrap();
        fs::remove_file(&path).unwrap();
        assert!(!target.replace(b"mine").unwrap());
        fs::write(&path, "two").unwrap();

        fs::hard_link(&path, dir.join("twin")).unwrap();
        let error = open().err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        fs::remove_file(dir.join("twin")).unwrap();
        if crate::current_uid() != 0 {
            fs::set_permissions(&path, Permissions::from_mode(0o444)).unwrap();
            let error = open().err().unwrap();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        }
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1, "a draft was left");
        fs::remove_dir_all(&dir).unwrap();
    }
}
