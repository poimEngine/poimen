//! Private working copy for a connected workspace. The library head and run
//! snapshot remain independent. Concurrent editors compare their checkpoint.
use super::{PatternTier, PatternsStudio, proposal::revision};
use poimen_config::patterns;
use poimen_domain::flow::Flow;
use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

#[derive(Serialize, Deserialize)]
struct Checkpoint {
    head: String,
    source: String,
    preview: Flow,
    cursor: usize,
    run: Option<String>,
}

pub(super) struct Recovery {
    path: PathBuf,
    head: String,
    seen: Option<String>,
    pub conflict: bool,
}

fn read(path: &Path) -> Result<Option<String>, String> {
    match patterns::read_private_canvas_draft(path) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

impl PatternsStudio {
    pub(super) fn recover_draft(&mut self) -> Result<(), String> {
        self.recovery = None;
        let Some(p) = self
            .current_pattern()
            .filter(|p| p.tier != PatternTier::Builtin)
        else {
            return Ok(());
        };
        let Some(lib) = &self.library else {
            return Ok(());
        };
        let entry = if p.path.is_some() {
            Some(lib.head(p.tier, &p.name)?)
        } else {
            None
        };
        let identity = match (&self.future_run, &entry) {
            (Some(run), _) => format!("run-{run}"),
            (_, Some(e)) => e.id.to_string(),
            _ => return Ok(()),
        };
        let head = match entry {
            Some(e) => e.revision.to_string(),
            None => revision(&self.draft.as_ref().ok_or("Missing draft")?.base),
        };
        let path = self
            .config_root
            .join("poimen/canvas-drafts")
            .join(format!("{identity}.json"));
        let raw = read(&path)?;
        let mut recovery = Recovery {
            path,
            head,
            seen: raw.as_deref().map(revision),
            conflict: false,
        };
        if let Some(raw) = raw {
            let saved: Checkpoint =
                serde_json::from_str(&raw).map_err(|e| format!("Cannot read canvas draft: {e}"))?;
            recovery.conflict = saved.head != recovery.head;
            let draft = self.draft.as_mut().ok_or("Missing base draft")?;
            if saved.source != draft.source() {
                recovery.head = saved.head;
                draft.restore(saved.source, saved.preview, saved.cursor, &self.config)?;
                self.future_run = saved.run;
                self.sync_from_draft();
                self.notice = if recovery.conflict {
                    "Recovered draft; library revision changed. Save under a new name.".into()
                } else {
                    "Recovered canvas draft".into()
                };
            }
        }
        self.recovery = Some(recovery);
        Ok(())
    }

    pub(crate) fn checkpoint_if_idle(&mut self) -> bool {
        if self
            .checkpoint_due
            .is_some_and(|t| std::time::Instant::now() >= t)
        {
            self.checkpoint_due = None;
            if let Err(e) = self.checkpoint() {
                self.notice = e;
                return true;
            }
        }
        false
    }

    pub fn checkpoint(&mut self) -> Result<(), String> {
        let Some(recovery) = &self.recovery else {
            return Ok(());
        };
        if !self.dirty && recovery.seen.is_none() {
            return Ok(());
        }
        let draft = self.draft.as_ref().ok_or("Missing source")?;
        let raw = self
            .dirty
            .then(|| {
                serde_json::to_string(&Checkpoint {
                    head: recovery.head.clone(),
                    source: draft.source().into(),
                    preview: draft.graph().clone(),
                    cursor: draft.cursor(),
                    run: self.future_run.clone(),
                })
            })
            .transpose()
            .map_err(|e| e.to_string())?;
        self.write_checkpoint(raw.as_deref())
    }

    pub(super) fn clear_checkpoint(&mut self) -> Result<(), String> {
        if self.recovery.as_ref().is_some_and(|r| r.seen.is_some()) {
            self.write_checkpoint(None)?;
        }
        Ok(())
    }

    fn write_checkpoint(&mut self, raw: Option<&str>) -> Result<(), String> {
        let recovery = self.recovery.as_mut().ok_or("Missing checkpoint")?;
        let dir = recovery.path.parent().ok_or("Invalid checkpoint path")?;
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|e| e.to_string())?;
        let guard =
            poimen_local::private_lock_file(&dir.join("drafts.lock")).map_err(|e| e.to_string())?;
        guard
            .try_lock()
            .map_err(|_| "Another editor is recording a draft. Retry.")?;
        let current = read(&recovery.path)?;
        if current.as_deref().map(revision) != recovery.seen {
            return Err("Another editor updated this draft. Save a separate pattern.".into());
        }
        if let Some(text) = raw {
            patterns::write_library_source(&recovery.path, text, current.is_some())
                .map_err(|e| e.to_string())?;
        } else if current.is_some() {
            fs::remove_file(&recovery.path).map_err(|e| e.to_string())?;
        }
        recovery.seen = raw.map(revision);
        Ok(())
    }
}
