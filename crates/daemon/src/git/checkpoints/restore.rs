//! Restore an explicit set of ordinary files. The temporary tree also covers
//! unstaged and untracked content, which HEAD and the real index cannot prove.
use super::{ROOT, git, objects, repository, save_tree, snapshot};
use crate::git::{Call, Outcome, STATUS_BYTES, Service, identity, lock, relative};
use poimen_protocol::v2::{git::GitPath, threads::RestorePlan};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use uuid::Uuid;

pub(crate) fn backup_ref(thread: Uuid, id: Uuid) -> String {
    format!("{ROOT}/{thread}/undo/{id}")
}

pub(crate) struct Source {
    pub name: String,
    pub commit: String,
    // An undo only touches files the corresponding restore could change.
    // The value identifies the content written by that restore.
    pub undo: Option<BTreeMap<String, String>>,
}

fn checked_path(path: &str) -> Outcome<()> {
    relative(&GitPath::new(path.as_bytes()))?;
    if path.starts_with(':') || path.split('/').any(|p| p.is_empty() || p == ".") {
        return Err("invalid_request");
    }
    Ok(())
}

impl Call<'_> {
    fn restore_output(&self, top: &Path, args: &[&str]) -> Outcome<Vec<u8>> {
        match self.output(git(top).args(args), STATUS_BYTES)? {
            Some((bytes, false)) => Ok(bytes),
            Some(_) => Err("restore_too_large"),
            None => Err("git_failed"),
        }
    }

    // Only the daemon can resolve a source and publish its backup. The client
    // never supplies a Git revision, an index or a patch.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn restore(
        &self,
        service: &Arc<Service>,
        cwd: &Path,
        source: Source,
        path: Option<&str>,
        confirm: Option<&str>,
        mut plan: RestorePlan,
        max_objects: u64,
        journal: impl FnOnce(Uuid, &str, &BTreeMap<String, String>) -> Outcome<()>,
    ) -> Outcome<RestorePlan> {
        if let Some(path) = path {
            checked_path(path)?;
        }
        let (top, dir) = repository(cwd)
            .map_err(|_| "git_failed")?
            .ok_or("checkpoint_missing")?;
        let version = self.version(&top)?;
        let _writing = self.write(service, &top, &version)?;
        let _saving = lock(&service.saving);
        let target = self.restore_output(&top, &["rev-parse", "--verify", &source.name])?;
        if target.strip_suffix(b"\n") != Some(source.commit.as_bytes()) {
            return Err("checkpoint_missing");
        }
        if objects(&top).map_err(|_| "git_failed")? > max_objects {
            return Err("quota_exceeded");
        }
        let (tree, oversize) = snapshot(&top, &dir).map_err(|_| "git_failed")?;
        let raw = self.restore_output(
            &top,
            &[
                "diff",
                "--raw",
                "--no-abbrev",
                "--no-renames",
                "--no-ext-diff",
                "--no-textconv",
                "-z",
                &tree,
                &source.commit,
                "--",
            ],
        )?;
        let mut fields = std::str::from_utf8(&raw)
            .map_err(|_| "invalid_path")?
            .split_terminator('\0');
        let mut changes = BTreeMap::new();
        while let Some(header) = fields.next() {
            let name = fields.next().ok_or("git_failed")?;
            if path.is_some_and(|p| p != name)
                || source.undo.as_ref().is_some_and(|m| !m.contains_key(name))
            {
                continue;
            }
            let parts: Vec<_> = header
                .trim_start_matches(':')
                .split_ascii_whitespace()
                .collect();
            let [old_mode, new_mode, old, new, kind] = parts.as_slice() else {
                return Err("git_failed");
            };
            // A file absent from the checkpoint belongs to the user. Only undo
            // may remove a file, and only the exact file we created previously.
            if *kind == "D" && source.undo.is_none() {
                continue;
            }
            if ![old_mode, new_mode]
                .iter()
                .all(|m| matches!(**m, "000000" | "100644" | "100755"))
                || oversize.iter().any(|p| p == name)
                || (*kind == "D"
                    && source
                        .undo
                        .as_ref()
                        .and_then(|u| u.get(name))
                        .is_none_or(|v| v != &format!("{old_mode}:{old}")))
            {
                plan.skipped.push(name.to_owned());
                continue;
            }
            changes.insert(name, (*kind, *old, format!("{new_mode}:{new}")));
        }
        let names = changes.keys().map(std::ffi::OsStr::new).collect::<Vec<_>>();
        let ignored = self.ignored(&top, &names)?.ok_or("checkpoint_missing")?;
        let mut scope = BTreeMap::new();
        let mut originals = BTreeMap::new();
        for ((name, (kind, old, oid)), ignored) in changes.into_iter().zip(ignored) {
            checked_path(name)?;
            if ignored || (kind == "A" && top.join(name).symlink_metadata().is_ok()) {
                plan.skipped.push(name.into());
                continue;
            }
            if kind == "D" {
                plan.remove.push(name.into());
            } else {
                plan.write.push(name.into());
            }
            if kind != "A" {
                originals.insert(name, old);
            }
            scope.insert(name.to_owned(), oid);
        }
        let staged = self.restore_output(
            &top,
            &[
                "diff",
                "--cached",
                "--name-only",
                "-z",
                "--no-renames",
                "--",
            ],
        )?;
        for name in std::str::from_utf8(&staged)
            .map_err(|_| "invalid_path")?
            .split_terminator('\0')
        {
            if scope.contains_key(name) {
                plan.staged.push(name.to_owned());
            }
        }
        let binding =
            serde_json::to_vec(&(&plan, identity(&top), path, &version, &tree, &source.commit))
                .map_err(|_| "internal")?;
        if binding.len() > 48 * 1024 || scope.len() > 512 {
            return Err("restore_too_large");
        }
        plan.confirm = format!("{:x}", Sha256::digest(binding));
        let Some(token) = confirm else {
            return Ok(plan);
        };
        if token != plan.confirm {
            return Err("conflict");
        }
        if scope.is_empty() {
            return Err("nothing_to_restore");
        }
        // A pathspec can match a whole directory after a file/directory swap.
        // Never feed Git a patch covering more than the displayed selection.
        let mut names = vec![
            "diff",
            "--name-only",
            "--no-renames",
            "-z",
            &tree,
            &source.commit,
            "--",
        ];
        names.extend(scope.keys().map(String::as_str));
        let touched = self.restore_output(&top, &names)?;
        if !touched
            .split(|b| *b == 0)
            .filter(|s| !s.is_empty())
            .eq(scope.keys().map(|name| name.as_bytes()))
        {
            return Err("conflict");
        }
        // A clean filter, EOL conversion or a skip-worktree bit must never
        // make a different blob look like a usable backup of the user's bytes.
        if !originals.is_empty() {
            let mut args = vec!["hash-object", "--no-filters", "--"];
            args.extend(originals.keys().copied());
            let hashes = self.restore_output(&top, &args)?;
            if !std::str::from_utf8(&hashes)
                .map_err(|_| "git_failed")?
                .lines()
                .eq(originals.values().copied())
            {
                return Err("backup_mismatch");
            }
        }
        let mut diff = git(&top);
        diff.args([
            "diff",
            "--full-index",
            "--binary",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            "--no-color",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            &tree,
            &source.commit,
            "--",
        ])
        .args(scope.keys());
        let patch = match self.output(&mut diff, 64 << 20)? {
            Some((data, false)) if !data.is_empty() => data,
            Some((_, true)) => return Err("restore_too_large"),
            _ => return Err("git_failed"),
        };
        let apply = |check: bool, bytes| {
            let mut command = git(&top);
            command.args(["apply", "--whitespace=nowarn", "--binary"]);
            if check {
                command.arg("--check");
            }
            self.run_with(&mut command, Some(bytes), false, &mut |_| true)
        };
        if !apply(true, patch.clone())? || self.version(&top)? != version {
            return Err("conflict");
        }
        let id = Uuid::now_v7();
        let name = backup_ref(plan.thread, id);
        let saved =
            save_tree(&top, &tree, &name, "Poimen before restore").map_err(|_| "backup_failed")?;
        journal(id, &saved, &scope)?;
        if self.version(&top)? != version
            || snapshot(&top, &dir).map_err(|_| "git_failed")?.0 != tree
        {
            return Err("conflict");
        }
        if !apply(false, patch)? {
            return Err("restore_failed");
        }
        plan.backup = Some(id);
        Ok(plan)
    }
}
