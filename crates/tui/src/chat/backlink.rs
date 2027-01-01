//! Host-local transfer references, independent of the editable thread title.
//! Each symlink's name and literal target are thread IDs. Reading uses read_link
//! so following a conversation never traverses filesystem links.
use poimen_sdk::control::Uuid;
use std::{
    fs, io,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
};

fn directory(socket: &Path) -> io::Result<PathBuf> {
    let runtime = socket.parent().ok_or(io::ErrorKind::InvalidInput)?;
    Ok(poimen_daemon::state_db_path(runtime).with_file_name("chat-transfers"))
}

pub(super) fn source(socket: &Path, thread: Uuid) -> Option<Uuid> {
    let target = fs::read_link(directory(socket).ok()?.join(thread.to_string())).ok()?;
    target.to_str()?.parse().ok()
}

pub(super) fn record(socket: &Path, thread: Uuid, parent: Uuid) -> io::Result<()> {
    let dir = directory(socket)?;
    poimen_local::ensure_owned_dir(&dir, poimen_local::current_uid())?;
    match symlink(parent.to_string(), dir.join(thread.to_string())) {
        Ok(()) => {}
        Err(e)
            if e.kind() == io::ErrorKind::AlreadyExists
                && source(socket, thread) == Some(parent) => {}
        Err(e) => return Err(e),
    }
    fs::File::open(dir)?.sync_all()
}
