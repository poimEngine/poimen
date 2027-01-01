//! Only an explicit selection snapshots a file. Uploads run on the order
//! connection after review, never while browsing or redrawing the screen.
use super::*;
use poimen_protocol::v2::threads::{MAX_ATTACHMENT_BYTES, MAX_ATTACHMENTS};
use std::ffi::OsStr;
use std::io::Read;
use std::sync::Arc;

#[derive(Clone, PartialEq)]
pub(super) struct Attachment {
    pub name: String,
    pub bytes: Arc<[u8]>,
}

impl std::fmt::Debug for Attachment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Attachment")
            .field("name", &self.name)
            .field("size", &self.bytes.len())
            .finish()
    }
}

impl Attachment {
    pub fn label(&self) -> String {
        format!("{} B  {}", self.bytes.len(), self.name)
    }
}

pub(super) struct Browser {
    root: std::fs::File,
    pub directory: String,
    pub entries: Vec<String>,
    pub limited: bool,
}

impl Browser {
    pub fn new(info: &ThreadInfo) -> Result<Self, String> {
        let path = info.cwd.bytes().ok_or("Unknown thread directory")?;
        let root = Path::new(OsStr::from_bytes(&path));
        if !root.is_absolute() {
            return Err("Unknown thread directory".into());
        }
        let mut browser = Self {
            root: poimen_local::open_dir(root).map_err(|e| e.to_string())?,
            directory: String::new(),
            entries: vec![],
            limited: false,
        };
        browser.visit("")?;
        Ok(browser)
    }

    pub fn visit(&mut self, name: &str) -> Result<(), String> {
        let here = Path::new(&self.directory);
        let path = if name == "../" {
            here.parent().ok_or("Already at the root")?.to_owned()
        } else {
            here.join(name)
        };
        let dir = poimen_local::open_beneath(&self.root, &path, true).map_err(|e| e.to_string())?;
        let mut entries = vec![];
        let mut scanned = 0;
        poimen_local::directory_names(&dir, &mut |name| {
            scanned += 1;
            if scanned > 1024 {
                return false;
            }
            let Ok(mut name) = name.into_string() else {
                return true;
            };
            if name.starts_with('.') || text::line(&name) != name {
                return true;
            }
            let Ok((mode, _)) = poimen_local::entry_at(&dir, OsStr::new(&name)) else {
                return true;
            };
            match mode & 0o170000 {
                0o040000 => name.push('/'),
                0o100000 => {}
                _ => return true,
            }
            entries.push(name);
            true
        })
        .map_err(|e| e.to_string())?;
        entries.sort();
        self.limited = scanned > 1024;
        self.directory = path.to_string_lossy().trim_end_matches('/').to_owned();
        if !self.directory.is_empty() {
            self.directory.push('/');
            entries.insert(0, "../".into());
        }
        self.entries = entries;
        Ok(())
    }

    pub fn add(&self, name: &str, files: &mut Vec<Attachment>) -> Result<(), String> {
        if files.len() >= MAX_ATTACHMENTS {
            return Err("At most 16 files".into());
        }
        let path = Path::new(&self.directory).join(name);
        let name = path.to_string_lossy().into_owned();
        if files.iter().any(|f| f.name == name) {
            return Err("Already attached".into());
        }
        let mut bytes = vec![];
        poimen_local::open_beneath(&self.root, &path, false)
            .map_err(|e| e.to_string())?
            .take(MAX_ATTACHMENT_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| e.to_string())?;
        if bytes.is_empty() || bytes.len() > MAX_ATTACHMENT_BYTES {
            return Err("Choose a file of 1 byte to 512 KiB".into());
        }
        if files.iter().map(|f| f.bytes.len()).sum::<usize>() + bytes.len() > 704 * 1024 {
            return Err("Attachments exceed 704 KiB in total".into());
        }
        files.push(Attachment {
            name,
            bytes: bytes.into(),
        });
        Ok(())
    }
}

impl Chat {
    pub(super) fn open_files(&mut self) {
        let Some(talk) = &mut self.talk else { return };
        let Some(info) = &talk.info else {
            self.note = "Still loading".into();
            return;
        };
        if self.sending.contains_key(&talk.thread) {
            self.note = "Wait for the previous message".into();
            return;
        }
        match Browser::new(info) {
            Ok(browser) => {
                let draft = self
                    .drafts
                    .get(&talk.thread)
                    .filter(|_| talk.mode == Mode::Write);
                talk.panel = Some(Panel::files(browser, draft));
            }
            Err(why) => self.note = format!("Cannot browse files: {why}"),
        }
    }
}
