//! Last observation for an explicit holder stop. This is diagnostic evidence,
//! never permission to signal a PID or to acknowledge an RPC.
use poimen_protocol::ExitInfo;
use poimen_protocol::holder::HolderCleanupCapability;
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

const MAX_RECEIPT: u64 = 8 << 20;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Receipt {
    pub session: String,
    pub holder_pid: u32,
    pub child_pid: u32,
    pub revision: u32,
    pub capability: HolderCleanupCapability,
    pub reaped_pids: Vec<u32>,
    pub surviving_pids: Vec<u32>,
    pub reclaimed_bytes: Option<u64>,
    pub note: Option<String>,
    pub exit: Option<ExitInfo>,
}

impl Receipt {
    pub fn complete(&self) -> bool {
        self.exit.is_some() && self.surviving_pids.is_empty()
    }

    /// The holder is the sole writer inside its private session directory.
    pub fn publish(&self, dir: &Path) -> io::Result<()> {
        let tmp = dir.join("cleanup.json.tmp");
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)?;
        let result = (|| {
            let bytes = serde_json::to_vec(self)?;
            if bytes.len() as u64 > MAX_RECEIPT {
                return Err(io::Error::other("cleanup receipt too large"));
            }
            file.write_all(&bytes)?;
            file.sync_all()?;
            fs::rename(&tmp, dir.join("cleanup.json"))
        })();
        if result.is_err() {
            let _ = fs::remove_file(tmp);
        }
        result
    }
}

pub fn read(
    dir: &Path,
    session: &str,
    holder_pid: u32,
    child_pid: u32,
) -> io::Result<Option<Receipt>> {
    let file = match crate::open_regular_beneath(dir, Path::new("cleanup.json")) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let meta = file.metadata()?;
    if meta.uid() != crate::current_uid() || meta.mode() & 0o077 != 0 || meta.nlink() != 1 {
        return Err(io::Error::other("untrusted cleanup receipt"));
    }
    let mut bytes = Vec::new();
    file.take(MAX_RECEIPT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_RECEIPT {
        return Err(io::Error::other("cleanup receipt too large"));
    }
    let receipt: Receipt = serde_json::from_slice(&bytes)?;
    if receipt.session != session
        || receipt.child_pid != child_pid
        || receipt.holder_pid != holder_pid
        || receipt.revision == 0
    {
        return Err(io::Error::other("cleanup identity mismatch"));
    }
    Ok(Some(receipt))
}
