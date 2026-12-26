//! Delegated input preparation, resumable 32 KiB transfers, path/secret isolation, and quota
//! enforcement (P17, #162, A17/A27).
//!
//! - Origin side ([`ArtifactPublisher`]): builds a content-addressed [`ArtifactManifest`] over an
//!   explicit list of relative paths, refusing absolute paths, `..` traversal, symlinks, and
//!   excluded secret/credential files so no secret ever enters the manifest or crosses the wire.
//! - Destination side ([`ArtifactStager`]): creates one private (`0700`) root per `attempt_uid`
//!   with single-writer lock semantics, blocks startup if existing staged inputs disagree on
//!   `input_revision` or `sha256`, pulls missing bytes in <= 32 KiB chunks resuming from the
//!   confirmed `.part` offset, enforces the byte quota before persisting, verifies per-file and
//!   manifest SHA-256 before atomic rename, and prepares a sanitized environment with zero host
//!   credentials copied by default.
use poimen_protocol::MAX_FRAME_LEN;
use poimen_protocol::v2::artifacts::{
    ARTIFACT_CHUNK_BYTES, ArtifactChunk, ArtifactEntry, ArtifactKind, ArtifactManifest,
    DEFAULT_ARTIFACT_QUOTA_BYTES,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use uuid::Uuid;

const MAX_MANIFEST_ENTRIES: usize = 4096;
const MAX_REL_PATH_LEN: usize = 512;
const SEAL_FILE: &str = ".poimen-manifest.json";
const STAGING_DIR: &str = ".staging";
const LOCK_FILE: &str = ".writer.lock";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArtifactError {
    /// Absolute path, `..` traversal, empty/invalid segment, or symlink detected.
    UnsafePath(String),
    /// Path matches excluded secret or credential patterns (never allowed across the channel).
    ExcludedSecret(String),
    /// Requester is not the manifest's authorized target machine.
    Forbidden,
    /// Manifest or requested file does not exist.
    NotFound,
    /// Manifest is past its `expires_at` deadline.
    Expired,
    /// Existing local inputs disagree on `input_revision` or content `sha256` (blocks startup).
    InputMismatch { expected: String, actual: String },
    /// Staging or transferring this artifact would exceed the local byte quota.
    QuotaExceeded { used: u64, needed: u64, limit: u64 },
    /// Chunk offset, size, encoding, frame bound, or manifest digest is malformed/corrupted.
    Corrupted(String),
    /// Downloaded file digest does not match the manifest's declared SHA-256.
    HashMismatch {
        path: String,
        expected: String,
        actual: String,
    },
    /// Another writer already holds the lock on this attempt directory.
    WriterBusy,
    /// Underlying filesystem error.
    Io(String),
}

impl ArtifactError {
    pub const fn code(&self) -> &'static str {
        match self {
            Self::UnsafePath(_) => "unsafe_path",
            Self::ExcludedSecret(_) => "excluded_secret",
            Self::Forbidden => "forbidden",
            Self::NotFound => "not_found",
            Self::Expired => "expired",
            Self::InputMismatch { .. } => "input_mismatch",
            Self::QuotaExceeded { .. } => "quota_exceeded",
            Self::Corrupted(_) => "corrupted",
            Self::HashMismatch { .. } => "hash_mismatch",
            Self::WriterBusy => "writer_busy",
            Self::Io(_) => "io_error",
        }
    }
}

impl From<io::Error> for ArtifactError {
    fn from(e: io::Error) -> Self {
        Self::Io(e.to_string())
    }
}

/// Validate a relative POSIX-style artifact path: rejects absolute paths, `..`, `.`, empty
/// segments, backslashes, NUL/control characters, `.git`, internal staging files, and secret paths.
pub fn validate_rel_path(rel: &str) -> Result<PathBuf, ArtifactError> {
    if rel.is_empty()
        || rel.len() > MAX_REL_PATH_LEN
        || rel.starts_with('/')
        || rel.contains('\\')
        || rel.chars().any(|c| c.is_control())
    {
        return Err(ArtifactError::UnsafePath(rel.to_owned()));
    }
    let mut out = PathBuf::new();
    let mut seg_count = 0usize;
    for raw in rel.split('/') {
        if raw.is_empty() || raw == "." || raw == ".." {
            return Err(ArtifactError::UnsafePath(rel.to_owned()));
        }
        if raw.eq_ignore_ascii_case(".git")
            || raw == SEAL_FILE
            || raw == STAGING_DIR
            || raw == LOCK_FILE
        {
            return Err(ArtifactError::UnsafePath(rel.to_owned()));
        }
        out.push(raw);
        seg_count += 1;
    }
    if seg_count == 0 || out.components().any(|c| !matches!(c, Component::Normal(_))) {
        return Err(ArtifactError::UnsafePath(rel.to_owned()));
    }
    if is_excluded_secret_path(rel) {
        return Err(ArtifactError::ExcludedSecret(rel.to_owned()));
    }
    Ok(out)
}

/// Return true when any path segment or filename matches known secret/credential files or folders.
/// Such files are never included in manifests, never served over the wire, and never staged.
pub fn is_excluded_secret_path(rel: &str) -> bool {
    for raw in rel.split('/') {
        let lower = raw.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            ".env"
                | ".ssh"
                | ".aws"
                | ".gnupg"
                | ".netrc"
                | ".npmrc"
                | ".pypirc"
                | "id_rsa"
                | "id_ed25519"
                | "id_ecdsa"
                | "id_dsa"
                | "kubeconfig"
                | "secrets"
                | "credentials"
                | "mesh.key"
        ) {
            return true;
        }
        if lower.starts_with(".env.")
            || lower.starts_with("id_rsa.")
            || lower.starts_with("id_ed25519.")
            || lower.ends_with(".pem")
            || lower.ends_with(".key")
            || lower.ends_with(".p12")
            || lower.ends_with(".pfx")
            || lower.ends_with(".jks")
            || lower.contains("kubeconfig")
            || lower.contains("secret")
            || lower.contains("credential")
        {
            return true;
        }
    }
    false
}

/// Build an isolated environment map for an attempt (A27): never inherits host environment
/// variables or credentials, and rejects secret-named keys even if explicitly passed.
pub fn sanitized_env(
    attempt_uid: Uuid,
    run_uid: Uuid,
    input_revision: &str,
    extra: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, ArtifactError> {
    let mut env = BTreeMap::new();
    env.insert("LC_ALL".into(), "C.UTF-8".into());
    env.insert("POIMEN_ATTEMPT_ID".into(), attempt_uid.to_string());
    env.insert("POIMEN_RUN_ID".into(), run_uid.to_string());
    env.insert("POIMEN_INPUT_REVISION".into(), input_revision.to_owned());
    for (k, v) in extra {
        let upper = k.to_ascii_uppercase();
        let forbidden = upper.contains("KEY")
            || upper.contains("TOKEN")
            || upper.contains("SECRET")
            || upper.contains("PASS")
            || upper.contains("CREDENTIAL")
            || upper.contains("KUBECONFIG")
            || upper.starts_with("AWS_")
            || upper.starts_with("SSH_")
            || upper.starts_with("ANTHROPIC_")
            || upper.starts_with("OPENAI_")
            || upper.starts_with("GH_")
            || upper.starts_with("POIMEN_");
        if forbidden {
            return Err(ArtifactError::ExcludedSecret(k.clone()));
        }
        env.insert(k.clone(), v.clone());
    }
    Ok(env)
}

/// Canonical SHA-256 over the sorted entry metadata (`path`, `size`, `sha256`).
pub fn manifest_digest(entries: &[ArtifactEntry]) -> String {
    let mut sorted: Vec<&ArtifactEntry> = entries.iter().collect();
    sorted.sort_by(|a, b| a.path.cmp(&b.path));
    let mut h = Sha256::new();
    for entry in sorted {
        h.update((entry.path.len() as u64).to_be_bytes());
        h.update(entry.path.as_bytes());
        h.update(entry.size.to_be_bytes());
        h.update(entry.sha256.as_bytes());
    }
    format!("{:x}", h.finalize())
}

fn sha256_file(path: &Path) -> Result<(u64, String), ArtifactError> {
    let mut file = File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = [0u8; 16 * 1024];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        h.update(&buf[..n]);
    }
    Ok((total, format!("{:x}", h.finalize())))
}

/// Walk every component under `root` and refuse any symlink at any depth (including the leaf).
fn resolve_no_symlinks(root: &Path, rel: &Path) -> Result<PathBuf, ArtifactError> {
    let root_meta = fs::symlink_metadata(root)?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return Err(ArtifactError::UnsafePath(root.display().to_string()));
    }
    let mut cur = root.to_path_buf();
    for comp in rel.components() {
        let Component::Normal(seg) = comp else {
            return Err(ArtifactError::UnsafePath(rel.display().to_string()));
        };
        cur.push(seg);
        let meta = match fs::symlink_metadata(&cur) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(ArtifactError::NotFound),
            Err(e) => return Err(ArtifactError::from(e)),
        };
        if meta.file_type().is_symlink() {
            return Err(ArtifactError::UnsafePath(rel.display().to_string()));
        }
    }
    let leaf_meta = fs::symlink_metadata(&cur)?;
    if !leaf_meta.is_file() {
        return Err(ArtifactError::UnsafePath(rel.display().to_string()));
    }
    Ok(cur)
}

/// Parameters for publishing a new input manifest on the origin machine.
#[derive(Debug, Clone)]
pub struct PublishRequest {
    pub artifact_uid: Uuid,
    pub producer: String,
    pub run_uid: Uuid,
    pub attempt_uid: Uuid,
    pub input_revision: String,
    pub kind: ArtifactKind,
    pub target: String,
    pub expires_at: i64,
}

struct PublishedArtifact {
    root: PathBuf,
    manifest: ArtifactManifest,
    entries_by_path: HashMap<String, ArtifactEntry>,
}

/// Origin-side artifact server: publishes manifests over authorized relative files (refusing
/// escapes, symlinks, and secrets) and serves <= 32 KiB chunks strictly to `manifest.target`.
#[derive(Default)]
pub struct ArtifactPublisher {
    artifacts: HashMap<Uuid, PublishedArtifact>,
}

impl ArtifactPublisher {
    pub fn new() -> Self {
        Self::default()
    }

    /// Build and register an [`ArtifactManifest`] for `requested_paths` under `source_root`.
    /// Rejects any unsafe path, symlink, missing file, or excluded secret file so no secret can
    /// ever enter the manifest or be served over the wire.
    pub fn publish(
        &mut self,
        source_root: &Path,
        req: PublishRequest,
        requested_paths: &[String],
    ) -> Result<ArtifactManifest, ArtifactError> {
        if requested_paths.is_empty()
            || requested_paths.len() > MAX_MANIFEST_ENTRIES
            || req.input_revision.trim().is_empty()
            || req.target.trim().is_empty()
            || req.producer.trim().is_empty()
        {
            return Err(ArtifactError::Corrupted(
                "invalid publish parameters".into(),
            ));
        }
        let mut seen = BTreeSet::new();
        let mut entries = Vec::with_capacity(requested_paths.len());
        let mut total_size = 0u64;
        for rel in requested_paths {
            let clean = validate_rel_path(rel)?;
            if !seen.insert(rel.clone()) {
                return Err(ArtifactError::Corrupted(format!("duplicate path {rel}")));
            }
            let full = resolve_no_symlinks(source_root, &clean)?;
            let (size, sha256) = sha256_file(&full)?;
            total_size = total_size
                .checked_add(size)
                .ok_or_else(|| ArtifactError::Corrupted("manifest size overflow".into()))?;
            entries.push(ArtifactEntry {
                path: rel.clone(),
                size,
                sha256,
            });
        }
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        let digest = manifest_digest(&entries);
        let manifest = ArtifactManifest {
            artifact_uid: req.artifact_uid,
            producer: req.producer,
            run_uid: req.run_uid,
            attempt_uid: req.attempt_uid,
            input_revision: req.input_revision,
            size: total_size,
            sha256: digest,
            kind: req.kind,
            target: req.target,
            expires_at: req.expires_at,
            entries: entries.clone(),
        };
        let entries_by_path = entries
            .into_iter()
            .map(|e| (e.path.clone(), e))
            .collect::<HashMap<_, _>>();
        self.artifacts.insert(
            req.artifact_uid,
            PublishedArtifact {
                root: source_root.to_path_buf(),
                manifest: manifest.clone(),
                entries_by_path,
            },
        );
        Ok(manifest)
    }

    /// Return the authorized manifest for `requester_peer` if target matches and not expired.
    pub fn serve_manifest(
        &self,
        requester_peer: &str,
        artifact_uid: Uuid,
        now_ms: i64,
    ) -> Result<ArtifactManifest, ArtifactError> {
        let published = self
            .artifacts
            .get(&artifact_uid)
            .ok_or(ArtifactError::NotFound)?;
        if published.manifest.target != requester_peer {
            return Err(ArtifactError::Forbidden);
        }
        if now_ms > published.manifest.expires_at {
            return Err(ArtifactError::Expired);
        }
        Ok(published.manifest.clone())
    }

    /// Serve one resumable chunk (at most [`ARTIFACT_CHUNK_BYTES`] binary bytes before base64)
    /// strictly to `manifest.target` for a path present in the manifest.
    pub fn serve_chunk(
        &self,
        requester_peer: &str,
        artifact_uid: Uuid,
        path: &str,
        offset: u64,
        max_bytes: u32,
        now_ms: i64,
    ) -> Result<ArtifactChunk, ArtifactError> {
        let published = self
            .artifacts
            .get(&artifact_uid)
            .ok_or(ArtifactError::NotFound)?;
        if published.manifest.target != requester_peer {
            return Err(ArtifactError::Forbidden);
        }
        if now_ms > published.manifest.expires_at {
            return Err(ArtifactError::Expired);
        }
        let clean = validate_rel_path(path)?;
        let entry = published
            .entries_by_path
            .get(path)
            .ok_or(ArtifactError::NotFound)?;
        if offset > entry.size {
            return Err(ArtifactError::Corrupted("offset past end of file".into()));
        }
        let full = resolve_no_symlinks(&published.root, &clean)?;
        let mut file = File::open(&full)?;
        let len = file.metadata()?.len();
        if len != entry.size {
            return Err(ArtifactError::Corrupted("source file changed size".into()));
        }
        let want = usize::min(
            (max_bytes as usize).clamp(1, ARTIFACT_CHUNK_BYTES),
            (entry.size - offset) as usize,
        );
        file.seek(SeekFrom::Start(offset))?;
        let mut buf = vec![0u8; want];
        file.read_exact(&mut buf)?;
        let end = offset + buf.len() as u64;
        let eof = end >= entry.size;
        let chunk = ArtifactChunk {
            artifact_uid,
            path: path.to_owned(),
            offset,
            total_size: entry.size,
            data: ArtifactChunk::encode(&buf),
            next_offset: (!eof).then_some(end),
            eof,
        };
        let encoded_len = serde_json::to_vec(&chunk)
            .map_err(|e| ArtifactError::Corrupted(e.to_string()))?
            .len();
        if encoded_len > MAX_FRAME_LEN - 512 {
            return Err(ArtifactError::Corrupted(
                "chunk exceeds protocol frame limit".into(),
            ));
        }
        Ok(chunk)
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct SealedManifest {
    artifact_uid: Uuid,
    input_revision: String,
    sha256: String,
    entries: Vec<ArtifactEntry>,
}

/// Verified, isolated attempt directory ready for execution.
#[derive(Debug, Clone)]
pub struct PreparedWorkspace {
    pub attempt_dir: PathBuf,
    pub manifest: ArtifactManifest,
    pub env: BTreeMap<String, String>,
}

/// Destination-side artifact stager with private `0700` per-attempt roots, byte quota enforcement,
/// resumable block staging, integrity checks, and mismatch blocking before start.
pub struct ArtifactStager {
    root: PathBuf,
    local_machine: String,
    quota_bytes: u64,
    active_writers: BTreeSet<Uuid>,
}

impl ArtifactStager {
    pub fn new(
        root: impl Into<PathBuf>,
        local_machine: impl Into<String>,
        quota_bytes: u64,
    ) -> Result<Self, ArtifactError> {
        let root = root.into();
        fs::create_dir_all(&root)?;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
        Ok(Self {
            root,
            local_machine: local_machine.into(),
            quota_bytes,
            active_writers: BTreeSet::new(),
        })
    }

    pub fn with_default_quota(
        root: impl Into<PathBuf>,
        local_machine: impl Into<String>,
    ) -> Result<Self, ArtifactError> {
        Self::new(root, local_machine, DEFAULT_ARTIFACT_QUOTA_BYTES)
    }

    pub fn attempt_dir(&self, attempt_uid: Uuid) -> PathBuf {
        self.root.join("attempts").join(attempt_uid.to_string())
    }

    /// Total bytes currently occupied by staged and partial files under this stager's root.
    pub fn used_bytes(&self) -> Result<u64, ArtifactError> {
        dir_bytes(&self.root)
    }

    /// Check whether `attempt_uid` already has verified local inputs matching `expected_revision`
    /// and `expected_sha256`.
    ///
    /// - Returns `Ok(true)` if the local sealed inputs match both revision AND every file's SHA-256
    ///   on disk (no re-download needed).
    /// - Returns `Ok(false)` if no inputs have been sealed yet for this attempt.
    /// - Returns `Err(ArtifactError::InputMismatch)` if sealed data exists with a different
    ///   revision, tampered/missing file bytes, or extra unauthorized files — blocking startup!
    pub fn verify_existing(
        &self,
        attempt_uid: Uuid,
        expected_revision: &str,
        expected_sha256: &str,
    ) -> Result<bool, ArtifactError> {
        let dir = self.attempt_dir(attempt_uid);
        let seal_path = dir.join(SEAL_FILE);
        if !seal_path.exists() {
            return Ok(false);
        }
        let raw = fs::read_to_string(&seal_path)?;
        let sealed: SealedManifest =
            serde_json::from_str(&raw).map_err(|e| ArtifactError::Corrupted(e.to_string()))?;
        if sealed.input_revision != expected_revision {
            return Err(ArtifactError::InputMismatch {
                expected: expected_revision.to_owned(),
                actual: sealed.input_revision,
            });
        }
        if sealed.sha256 != expected_sha256 {
            return Err(ArtifactError::InputMismatch {
                expected: expected_sha256.to_owned(),
                actual: sealed.sha256,
            });
        }
        // Re-hash every declared file on disk (without following symlinks) to catch silent local
        // divergence before allowing startup.
        let mut actual_entries = Vec::with_capacity(sealed.entries.len());
        let mut expected_paths = BTreeSet::new();
        for entry in &sealed.entries {
            let clean = validate_rel_path(&entry.path)?;
            expected_paths.insert(clean.clone());
            let full = match resolve_no_symlinks(&dir, &clean) {
                Ok(p) => p,
                Err(ArtifactError::NotFound) => {
                    return Err(ArtifactError::InputMismatch {
                        expected: entry.sha256.clone(),
                        actual: "missing".into(),
                    });
                }
                Err(e) => return Err(e),
            };
            let (size, sha256) = sha256_file(&full)?;
            if size != entry.size || sha256 != entry.sha256 {
                return Err(ArtifactError::InputMismatch {
                    expected: entry.sha256.clone(),
                    actual: sha256,
                });
            }
            actual_entries.push(ArtifactEntry {
                path: entry.path.clone(),
                size,
                sha256,
            });
        }
        let actual_digest = manifest_digest(&actual_entries);
        if actual_digest != expected_sha256 {
            return Err(ArtifactError::InputMismatch {
                expected: expected_sha256.to_owned(),
                actual: actual_digest,
            });
        }
        // Also ensure no stray untracked file was dropped into the attempt directory.
        let mut disk_files = BTreeSet::new();
        collect_user_files(&dir, Path::new(""), &mut disk_files)?;
        if disk_files != expected_paths {
            return Err(ArtifactError::InputMismatch {
                expected: expected_sha256.to_owned(),
                actual: "extra_files".into(),
            });
        }
        Ok(true)
    }

    /// Pull and stage every entry of `manifest` into a private `0700` directory for
    /// `manifest.attempt_uid`, resuming interrupted files by confirmed offset, enforcing quota and
    /// SHA-256 verification before atomic rename, and returning a sanitized environment.
    pub fn fetch_and_stage<F>(
        &mut self,
        manifest: &ArtifactManifest,
        now_ms: i64,
        extra_env: &BTreeMap<String, String>,
        mut fetch_chunk: F,
    ) -> Result<PreparedWorkspace, ArtifactError>
    where
        F: FnMut(&str, u64, u32) -> Result<ArtifactChunk, ArtifactError>,
    {
        validate_manifest(manifest, &self.local_machine, now_ms)?;
        let env = sanitized_env(
            manifest.attempt_uid,
            manifest.run_uid,
            &manifest.input_revision,
            extra_env,
        )?;

        if !self.active_writers.insert(manifest.attempt_uid) {
            return Err(ArtifactError::WriterBusy);
        }
        let result = self.stage_locked(manifest, &env, &mut fetch_chunk);
        self.active_writers.remove(&manifest.attempt_uid);
        result
    }

    fn stage_locked<F>(
        &self,
        manifest: &ArtifactManifest,
        env: &BTreeMap<String, String>,
        fetch_chunk: &mut F,
    ) -> Result<PreparedWorkspace, ArtifactError>
    where
        F: FnMut(&str, u64, u32) -> Result<ArtifactChunk, ArtifactError>,
    {
        // If already sealed locally, verify revision + every file's hash; block on any mismatch!
        if self.verify_existing(
            manifest.attempt_uid,
            &manifest.input_revision,
            &manifest.sha256,
        )? {
            return Ok(PreparedWorkspace {
                attempt_dir: self.attempt_dir(manifest.attempt_uid),
                manifest: manifest.clone(),
                env: env.clone(),
            });
        }

        let attempt_dir = self.attempt_dir(manifest.attempt_uid);
        let staging_dir = attempt_dir.join(STAGING_DIR);
        fs::create_dir_all(&staging_dir)?;
        fs::set_permissions(&attempt_dir, fs::Permissions::from_mode(0o700))?;
        fs::set_permissions(&staging_dir, fs::Permissions::from_mode(0o700))?;

        // Compute remaining bytes needed (accounting for valid partial files we will resume) and
        // enforce quota BEFORE transferring additional data.
        let mut needed_bytes = 0u64;
        for entry in &manifest.entries {
            let clean = validate_rel_path(&entry.path)?;
            let final_path = attempt_dir.join(&clean);
            if final_path.exists() {
                let resolved = resolve_no_symlinks(&attempt_dir, &clean)?;
                let (sz, digest) = sha256_file(&resolved)?;
                if sz == entry.size && digest == entry.sha256 {
                    continue;
                }
                return Err(ArtifactError::InputMismatch {
                    expected: entry.sha256.clone(),
                    actual: digest,
                });
            }
            let part_path = part_file_path(&staging_dir, &entry.path);
            let have = if part_path.exists() {
                let len = fs::symlink_metadata(&part_path)?.len();
                if len > entry.size {
                    let _ = fs::remove_file(&part_path);
                    0
                } else {
                    len
                }
            } else {
                0
            };
            needed_bytes = needed_bytes
                .checked_add(entry.size - have)
                .ok_or_else(|| ArtifactError::Corrupted("quota overflow".into()))?;
        }
        let used = self.used_bytes()?;
        if used.saturating_add(needed_bytes) > self.quota_bytes {
            return Err(ArtifactError::QuotaExceeded {
                used,
                needed: needed_bytes,
                limit: self.quota_bytes,
            });
        }

        // Pull each entry with offset resume and verify SHA-256 before atomic rename.
        for entry in &manifest.entries {
            let clean = validate_rel_path(&entry.path)?;
            let final_path = attempt_dir.join(&clean);
            if final_path.exists() {
                continue;
            }
            let part_path = part_file_path(&staging_dir, &entry.path);
            let mut offset = if part_path.exists() {
                let meta = fs::symlink_metadata(&part_path)?;
                if meta.file_type().is_symlink() {
                    return Err(ArtifactError::UnsafePath(entry.path.clone()));
                }
                meta.len()
            } else {
                0
            };

            let mut part = OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .mode(0o600)
                .open(&part_path)?;
            part.seek(SeekFrom::Start(offset))?;

            while offset < entry.size || (entry.size == 0 && offset == 0) {
                let chunk = fetch_chunk(&entry.path, offset, ARTIFACT_CHUNK_BYTES as u32)?;
                if chunk.artifact_uid != manifest.artifact_uid
                    || chunk.path != entry.path
                    || chunk.offset != offset
                    || chunk.total_size != entry.size
                {
                    return Err(ArtifactError::Corrupted(format!(
                        "chunk header mismatch for {}",
                        entry.path
                    )));
                }
                let raw = chunk.bytes().ok_or_else(|| {
                    ArtifactError::Corrupted(format!("invalid base64 chunk for {}", entry.path))
                })?;
                if raw.len() > ARTIFACT_CHUNK_BYTES {
                    return Err(ArtifactError::Corrupted(format!(
                        "chunk exceeds 32 KiB limit for {}",
                        entry.path
                    )));
                }
                let next = offset
                    .checked_add(raw.len() as u64)
                    .ok_or_else(|| ArtifactError::Corrupted("offset overflow".into()))?;
                if next > entry.size {
                    let _ = fs::remove_file(&part_path);
                    return Err(ArtifactError::Corrupted(format!(
                        "chunk exceeds declared size for {}",
                        entry.path
                    )));
                }
                if self.used_bytes()?.saturating_add(raw.len() as u64) > self.quota_bytes {
                    return Err(ArtifactError::QuotaExceeded {
                        used: self.used_bytes()?,
                        needed: raw.len() as u64,
                        limit: self.quota_bytes,
                    });
                }
                if !raw.is_empty() {
                    part.write_all(&raw)?;
                    part.sync_data()?;
                }
                offset = next;
                if chunk.eof || offset == entry.size {
                    break;
                }
                if raw.is_empty() {
                    return Err(ArtifactError::Corrupted(format!(
                        "empty non-eof chunk for {}",
                        entry.path
                    )));
                }
            }
            drop(part);

            // Verify exact size and SHA-256 BEFORE publishing to the attempt directory!
            let (actual_size, actual_sha) = sha256_file(&part_path)?;
            if actual_size != entry.size || actual_sha != entry.sha256 {
                let _ = fs::remove_file(&part_path);
                return Err(ArtifactError::HashMismatch {
                    path: entry.path.clone(),
                    expected: entry.sha256.clone(),
                    actual: actual_sha,
                });
            }
            create_parents_no_symlinks(&attempt_dir, &clean)?;
            fs::rename(&part_path, &final_path)?;
            fs::set_permissions(&final_path, fs::Permissions::from_mode(0o600))?;
        }

        // Seal manifest atomically and run full post-stage verification.
        let seal = SealedManifest {
            artifact_uid: manifest.artifact_uid,
            input_revision: manifest.input_revision.clone(),
            sha256: manifest.sha256.clone(),
            entries: manifest.entries.clone(),
        };
        let seal_tmp = staging_dir.join("manifest.json.tmp");
        let mut f = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&seal_tmp)?;
        f.write_all(
            serde_json::to_string_pretty(&seal)
                .map_err(|e| ArtifactError::Corrupted(e.to_string()))?
                .as_bytes(),
        )?;
        f.sync_all()?;
        drop(f);
        fs::rename(&seal_tmp, attempt_dir.join(SEAL_FILE))?;
        let _ = fs::remove_dir_all(&staging_dir);

        let verified = self.verify_existing(
            manifest.attempt_uid,
            &manifest.input_revision,
            &manifest.sha256,
        )?;
        if !verified {
            return Err(ArtifactError::Corrupted(
                "sealed manifest failed verification".into(),
            ));
        }

        Ok(PreparedWorkspace {
            attempt_dir,
            manifest: manifest.clone(),
            env: env.clone(),
        })
    }
}

fn validate_manifest(
    manifest: &ArtifactManifest,
    local_machine: &str,
    now_ms: i64,
) -> Result<(), ArtifactError> {
    if manifest.target != local_machine {
        return Err(ArtifactError::Forbidden);
    }
    if now_ms > manifest.expires_at {
        return Err(ArtifactError::Expired);
    }
    if manifest.entries.is_empty()
        || manifest.entries.len() > MAX_MANIFEST_ENTRIES
        || manifest.input_revision.trim().is_empty()
    {
        return Err(ArtifactError::Corrupted("invalid manifest".into()));
    }
    let mut seen = BTreeSet::new();
    let mut total = 0u64;
    for entry in &manifest.entries {
        validate_rel_path(&entry.path)?;
        if !seen.insert(&entry.path) {
            return Err(ArtifactError::Corrupted(format!(
                "duplicate entry {}",
                entry.path
            )));
        }
        if entry.sha256.len() != 64 || !entry.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(ArtifactError::Corrupted(format!(
                "invalid sha256 for {}",
                entry.path
            )));
        }
        total = total
            .checked_add(entry.size)
            .ok_or_else(|| ArtifactError::Corrupted("size overflow".into()))?;
    }
    if total != manifest.size {
        return Err(ArtifactError::Corrupted(
            "manifest total size mismatch".into(),
        ));
    }
    let expected_digest = manifest_digest(&manifest.entries);
    if expected_digest != manifest.sha256 {
        return Err(ArtifactError::Corrupted("manifest digest mismatch".into()));
    }
    Ok(())
}

fn part_file_path(staging_dir: &Path, rel: &str) -> PathBuf {
    let key = format!("{:x}", Sha256::digest(rel.as_bytes()));
    staging_dir.join(format!("{key}.part"))
}

fn create_parents_no_symlinks(root: &Path, rel: &Path) -> Result<(), ArtifactError> {
    let mut cur = root.to_path_buf();
    if let Some(parent) = rel.parent() {
        for comp in parent.components() {
            let Component::Normal(seg) = comp else {
                return Err(ArtifactError::UnsafePath(rel.display().to_string()));
            };
            cur.push(seg);
            match fs::symlink_metadata(&cur) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() || !meta.is_dir() {
                        return Err(ArtifactError::UnsafePath(rel.display().to_string()));
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    fs::create_dir(&cur)?;
                    fs::set_permissions(&cur, fs::Permissions::from_mode(0o700))?;
                }
                Err(e) => return Err(ArtifactError::from(e)),
            }
        }
    }
    Ok(())
}

fn collect_user_files(
    dir: &Path,
    rel_prefix: &Path,
    out: &mut BTreeSet<PathBuf>,
) -> Result<(), ArtifactError> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if rel_prefix.as_os_str().is_empty()
            && (name_str == SEAL_FILE || name_str == STAGING_DIR || name_str == LOCK_FILE)
        {
            continue;
        }
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            return Err(ArtifactError::UnsafePath(path.display().to_string()));
        }
        let rel = rel_prefix.join(&name);
        if meta.is_dir() {
            collect_user_files(&path, &rel, out)?;
        } else if meta.is_file() {
            out.insert(rel);
        }
    }
    Ok(())
}

fn dir_bytes(dir: &Path) -> Result<u64, ArtifactError> {
    let mut total = 0u64;
    if !dir.exists() {
        return Ok(0);
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let meta = fs::symlink_metadata(entry.path())?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            total = total.saturating_add(dir_bytes(&entry.path())?);
        } else if meta.is_file() {
            total = total.saturating_add(meta.len());
        }
    }
    Ok(total)
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
