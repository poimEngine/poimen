//! Project and user worktree lifecycle scripts (`[worktree]`, P70 / #343).
//!
//! Declares `setup`, `run`, and `cleanup` commands with explicit timeout bounds and computes a
//! length-prefixed SHA-256 fingerprint over the command specification AND any referenced script
//! files inside the repository. Repository scripts NEVER execute until the operator approves that
//! exact fingerprint on the current machine; any edit to config or script content invalidates
//! approval.

use crate::load::MAX_FILE_BYTES;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

pub const DEFAULT_WORKTREE_TIMEOUT_SECS: u64 = 300;
pub const MAX_WORKTREE_TIMEOUT_SECS: u64 = 3600;
pub const MAX_WORKTREE_SCRIPT_ARGS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WorktreeScriptKind {
    Setup,
    Run,
    Cleanup,
}

impl WorktreeScriptKind {
    pub const ALL: [Self; 3] = [Self::Setup, Self::Run, Self::Cleanup];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Setup => "setup",
            Self::Run => "run",
            Self::Cleanup => "cleanup",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "setup" => Some(Self::Setup),
            "run" => Some(Self::Run),
            "cleanup" => Some(Self::Cleanup),
            _ => None,
        }
    }
}

/// Raw TOML representation of one worktree script (`[worktree.setup|run|cleanup]`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawWorktreeScript {
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    pub timeout_secs: Option<u64>,
}

/// Raw TOML representation of `[worktree]`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawWorktreeConfig {
    pub timeout_secs: Option<u64>,
    pub setup: Option<RawWorktreeScript>,
    pub run: Option<RawWorktreeScript>,
    pub cleanup: Option<RawWorktreeScript>,
}

/// Validated worktree lifecycle script specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeScript {
    pub program: String,
    pub args: Vec<String>,
    /// Optional per-script timeout; falls back to `WorktreeConfig::timeout_secs`.
    pub timeout_secs: Option<u64>,
}

impl WorktreeScript {
    pub(crate) fn from_raw(
        kind: WorktreeScriptKind,
        raw: RawWorktreeScript,
    ) -> Result<Self, (String, String)> {
        let prefix = format!("worktree.{}", kind.as_str());
        if raw.program.trim().is_empty() {
            return Err((
                format!("{prefix}.program"),
                "program must not be empty".into(),
            ));
        }
        if raw.program.contains('\0') || raw.program.contains('\n') || raw.program.contains('\r') {
            return Err((
                format!("{prefix}.program"),
                "program must not contain NUL or newline characters".into(),
            ));
        }
        if raw.args.len() > MAX_WORKTREE_SCRIPT_ARGS {
            return Err((
                format!("{prefix}.args"),
                format!("at most {MAX_WORKTREE_SCRIPT_ARGS} arguments are allowed"),
            ));
        }
        for arg in &raw.args {
            if arg.contains('\0') {
                return Err((
                    format!("{prefix}.args"),
                    "arguments must not contain NUL bytes".into(),
                ));
            }
        }
        if let Some(secs) = raw.timeout_secs
            && !(1..=MAX_WORKTREE_TIMEOUT_SECS).contains(&secs)
        {
            return Err((
                format!("{prefix}.timeout_secs"),
                format!("timeout_secs must be within 1..={MAX_WORKTREE_TIMEOUT_SECS}"),
            ));
        }
        Ok(Self {
            program: raw.program,
            args: raw.args,
            timeout_secs: raw.timeout_secs,
        })
    }

    pub fn effective_timeout_secs(&self, default_timeout_secs: u64) -> u64 {
        self.timeout_secs.unwrap_or(default_timeout_secs)
    }

    /// Compute the operator-approved SHA-256 fingerprint for this script in `repo_root`, reading
    /// any repo-relative script files from `checkout_root` (the exact checkout whose files will run).
    ///
    /// Includes the canonical repository root, script kind, program, arguments, effective timeout,
    /// AND the exact regular file bytes of any referenced script files inside `checkout_root`.
    /// Symlinks and path traversal outside `checkout_root` are rejected.
    pub fn fingerprint(
        &self,
        repo_root: &Path,
        checkout_root: &Path,
        kind: WorktreeScriptKind,
        default_timeout_secs: u64,
    ) -> Result<String, String> {
        let canonical_root = repo_root
            .canonicalize()
            .map_err(|e| format!("cannot resolve repo root {}: {e}", repo_root.display()))?;
        if !canonical_root.is_dir() {
            return Err(format!(
                "repo root {} is not a directory",
                canonical_root.display()
            ));
        }
        let canonical_checkout = checkout_root
            .canonicalize()
            .map_err(|e| format!("cannot resolve checkout {}: {e}", checkout_root.display()))?;
        if !canonical_checkout.is_dir() {
            return Err(format!(
                "checkout {} is not a directory",
                canonical_checkout.display()
            ));
        }

        let effective_timeout = self.effective_timeout_secs(default_timeout_secs);
        let mut hash = Sha256::new();
        update_lp(&mut hash, b"poimen-worktree-script-v1");
        update_lp(&mut hash, canonical_root.to_string_lossy().as_bytes());
        update_lp(&mut hash, kind.as_str().as_bytes());
        update_lp(&mut hash, self.program.as_bytes());
        hash.update((self.args.len() as u64).to_be_bytes());
        for arg in &self.args {
            update_lp(&mut hash, arg.as_bytes());
        }
        hash.update(effective_timeout.to_be_bytes());

        // Hash the program file itself whenever it is a relative/repo path.
        if is_repo_relative_path(&self.program) {
            let (rel, bytes) = read_repo_regular_file(&canonical_checkout, &self.program)?;
            update_lp(&mut hash, b"program-file");
            update_lp(&mut hash, rel.as_bytes());
            update_lp(&mut hash, &bytes);
        }

        // Also hash any argument that references a repo-relative script file (e.g. `sh ./scripts/setup.sh`).
        for (idx, arg) in self.args.iter().enumerate() {
            if is_repo_relative_path(arg) {
                let (rel, bytes) = read_repo_regular_file(&canonical_checkout, arg)?;
                update_lp(&mut hash, b"arg-file");
                hash.update((idx as u64).to_be_bytes());
                update_lp(&mut hash, rel.as_bytes());
                update_lp(&mut hash, &bytes);
            }
        }

        Ok(format!("{:x}", hash.finalize()))
    }
}

/// Validated `[worktree]` configuration section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeConfig {
    pub timeout_secs: u64,
    pub setup: Option<WorktreeScript>,
    pub run: Option<WorktreeScript>,
    pub cleanup: Option<WorktreeScript>,
}

impl Default for WorktreeConfig {
    fn default() -> Self {
        Self {
            timeout_secs: DEFAULT_WORKTREE_TIMEOUT_SECS,
            setup: None,
            run: None,
            cleanup: None,
        }
    }
}

impl WorktreeConfig {
    pub fn script(&self, kind: WorktreeScriptKind) -> Option<&WorktreeScript> {
        match kind {
            WorktreeScriptKind::Setup => self.setup.as_ref(),
            WorktreeScriptKind::Run => self.run.as_ref(),
            WorktreeScriptKind::Cleanup => self.cleanup.as_ref(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.setup.is_none() && self.run.is_none() && self.cleanup.is_none()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PartialWorktreeConfig {
    pub timeout_secs: Option<u64>,
    pub setup: Option<WorktreeScript>,
    pub run: Option<WorktreeScript>,
    pub cleanup: Option<WorktreeScript>,
}

impl PartialWorktreeConfig {
    pub(crate) fn is_set(&self) -> bool {
        self.timeout_secs.is_some()
            || self.setup.is_some()
            || self.run.is_some()
            || self.cleanup.is_some()
    }

    pub(crate) fn from_raw(raw: RawWorktreeConfig) -> Result<Self, (String, String)> {
        if let Some(secs) = raw.timeout_secs
            && !(1..=MAX_WORKTREE_TIMEOUT_SECS).contains(&secs)
        {
            return Err((
                "worktree.timeout_secs".into(),
                format!("timeout_secs must be within 1..={MAX_WORKTREE_TIMEOUT_SECS}"),
            ));
        }
        let setup = raw
            .setup
            .map(|s| WorktreeScript::from_raw(WorktreeScriptKind::Setup, s))
            .transpose()?;
        let run = raw
            .run
            .map(|s| WorktreeScript::from_raw(WorktreeScriptKind::Run, s))
            .transpose()?;
        let cleanup = raw
            .cleanup
            .map(|s| WorktreeScript::from_raw(WorktreeScriptKind::Cleanup, s))
            .transpose()?;
        Ok(Self {
            timeout_secs: raw.timeout_secs,
            setup,
            run,
            cleanup,
        })
    }

    pub(crate) fn apply(self, base: WorktreeConfig) -> WorktreeConfig {
        WorktreeConfig {
            timeout_secs: self.timeout_secs.unwrap_or(base.timeout_secs),
            setup: self.setup.or(base.setup),
            run: self.run.or(base.run),
            cleanup: self.cleanup.or(base.cleanup),
        }
    }
}

fn update_lp(hash: &mut Sha256, bytes: &[u8]) {
    hash.update((bytes.len() as u64).to_be_bytes());
    hash.update(bytes);
}

fn is_repo_relative_path(raw: &str) -> bool {
    raw.starts_with("./") || raw.starts_with("../")
}

/// Safely read a regular file strictly inside `canonical_root`, rejecting symlinks and traversal.
fn read_repo_regular_file(
    canonical_root: &Path,
    raw_rel: &str,
) -> Result<(String, Vec<u8>), String> {
    let rel = Path::new(raw_rel);
    if rel.is_absolute() {
        return Err(format!(
            "worktree script path {raw_rel:?} must be relative to the repository root"
        ));
    }
    let mut normalized = PathBuf::new();
    let mut cur = canonical_root.to_path_buf();
    for comp in rel.components() {
        match comp {
            Component::CurDir => continue,
            Component::Normal(seg) => {
                normalized.push(seg);
                cur.push(seg);
                let meta = fs::symlink_metadata(&cur).map_err(|e| {
                    format!(
                        "cannot inspect worktree script {}: {e}",
                        normalized.display()
                    )
                })?;
                if meta.file_type().is_symlink() {
                    return Err(format!(
                        "worktree script path {} must not traverse or point to a symlink",
                        normalized.display()
                    ));
                }
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "worktree script path {raw_rel:?} escapes the repository root"
                ));
            }
        }
    }
    if normalized.as_os_str().is_empty() {
        return Err(format!("invalid worktree script path {raw_rel:?}"));
    }
    let meta = fs::symlink_metadata(&cur)
        .map_err(|e| format!("cannot stat worktree script {}: {e}", normalized.display()))?;
    if !meta.is_file() {
        return Err(format!(
            "worktree script {} must be a regular file",
            normalized.display()
        ));
    }
    if meta.len() > MAX_FILE_BYTES {
        return Err(format!(
            "worktree script {} exceeds {} bytes",
            normalized.display(),
            MAX_FILE_BYTES
        ));
    }
    let mut file = File::open(&cur)
        .map_err(|e| format!("cannot open worktree script {}: {e}", normalized.display()))?;
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.by_ref()
        .take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("cannot read worktree script {}: {e}", normalized.display()))?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(format!(
            "worktree script {} exceeds {} bytes",
            normalized.display(),
            MAX_FILE_BYTES
        ));
    }
    Ok((normalized.to_string_lossy().into_owned(), bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn temp_repo(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "poimen-cfg-wt-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("scripts")).unwrap();
        dir
    }

    #[test]
    fn fingerprint_changes_when_script_file_or_args_change() {
        let repo = temp_repo("fp");
        let script_path = repo.join("scripts/setup.sh");
        fs::write(&script_path, "#!/bin/sh\necho v1\n").unwrap();

        let s1 = WorktreeScript {
            program: "./scripts/setup.sh".into(),
            args: vec!["--fast".into()],
            timeout_secs: Some(60),
        };
        let fp1 = s1
            .fingerprint(&repo, &repo, WorktreeScriptKind::Setup, 300)
            .unwrap();

        // Editing the referenced file on disk invalidates the fingerprint.
        fs::write(&script_path, "#!/bin/sh\necho v2\n").unwrap();
        let fp2 = s1
            .fingerprint(&repo, &repo, WorktreeScriptKind::Setup, 300)
            .unwrap();
        assert_ne!(fp1, fp2);

        // Editing arguments invalidates the fingerprint.
        let s2 = WorktreeScript {
            args: vec!["--full".into()],
            ..s1.clone()
        };
        let fp3 = s2
            .fingerprint(&repo, &repo, WorktreeScriptKind::Setup, 300)
            .unwrap();
        assert_ne!(fp2, fp3);

        // Also catches repo-relative script passed as an argument to `sh`.
        let s3 = WorktreeScript {
            program: "sh".into(),
            args: vec!["./scripts/setup.sh".into()],
            timeout_secs: None,
        };
        let fp4 = s3
            .fingerprint(&repo, &repo, WorktreeScriptKind::Setup, 300)
            .unwrap();
        fs::write(&script_path, "#!/bin/sh\necho v3\n").unwrap();
        let fp5 = s3
            .fingerprint(&repo, &repo, WorktreeScriptKind::Setup, 300)
            .unwrap();
        assert_ne!(fp4, fp5);

        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn fingerprint_rejects_symlinks_and_parent_traversal() {
        let repo = temp_repo("sec");
        let outside = repo.parent().unwrap().join("outside-script.sh");
        fs::write(&outside, "#!/bin/sh\necho evil\n").unwrap();
        symlink(&outside, repo.join("scripts/link.sh")).unwrap();

        let sym = WorktreeScript {
            program: "./scripts/link.sh".into(),
            args: vec![],
            timeout_secs: None,
        };
        assert!(
            sym.fingerprint(&repo, &repo, WorktreeScriptKind::Setup, 300)
                .unwrap_err()
                .contains("symlink")
        );

        let escape = WorktreeScript {
            program: "../outside-script.sh".into(),
            args: vec![],
            timeout_secs: None,
        };
        assert!(
            escape
                .fingerprint(&repo, &repo, WorktreeScriptKind::Setup, 300)
                .unwrap_err()
                .contains("escapes")
        );

        let _ = fs::remove_file(&outside);
        let _ = fs::remove_dir_all(&repo);
    }
}
