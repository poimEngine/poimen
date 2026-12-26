use super::*;
use std::cell::Cell;
use std::os::unix::fs::symlink;

const PEER_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const PEER_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const PEER_C: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
const NOW_MS: i64 = 1_800_000_000_000;

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!("poimen-art-{label}-{}", Uuid::now_v7()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn req(attempt_uid: Uuid, rev: &str, target: &str) -> PublishRequest {
    PublishRequest {
        artifact_uid: Uuid::now_v7(),
        producer: PEER_A.into(),
        run_uid: Uuid::now_v7(),
        attempt_uid,
        input_revision: rev.into(),
        kind: ArtifactKind::Input,
        target: target.into(),
        expires_at: NOW_MS + 600_000,
    }
}

/// Acceptance #1: A destination with different local data (different revision, modified file, or
/// extra tampered file) is blocked BEFORE startup. No test secret (files or environment variables)
/// ever crosses the channel.
#[test]
fn mismatched_destination_data_blocks_before_start_and_no_secret_crosses_channel() {
    let src = TempDir::new("src-secret");
    let dst = TempDir::new("dst-secret");

    fs::create_dir_all(src.path().join("data")).unwrap();
    fs::write(src.path().join("data/sample.csv"), b"x,y\n1,2\n").unwrap();
    // Place realistic test secrets alongside authorized inputs.
    fs::write(src.path().join(".env"), b"API_KEY=DO_NOT_LEAK\n").unwrap();
    fs::write(src.path().join("data/prod.pem"), b"PRIVATE_KEY_BLOB\n").unwrap();
    fs::write(src.path().join("kubeconfig.txt"), b"CLUSTER_SECRET\n").unwrap();

    let mut publisher = ArtifactPublisher::new();
    let attempt = Uuid::now_v7();

    // Any attempt to include secret files in the manifest is strictly rejected before publishing.
    for secret in [".env", "data/prod.pem", "kubeconfig.txt"] {
        let err = publisher
            .publish(
                src.path(),
                req(attempt, "rev-1", PEER_B),
                &["data/sample.csv".into(), secret.into()],
            )
            .unwrap_err();
        assert_eq!(err.code(), "excluded_secret", "{secret}: {err:?}");
    }

    // Publish ONLY the authorized file.
    let manifest = publisher
        .publish(
            src.path(),
            req(attempt, "rev-1", PEER_B),
            &["data/sample.csv".into()],
        )
        .unwrap();

    // Verify no secret bytes cross the wire and third machine C is forbidden.
    assert_eq!(
        publisher
            .serve_manifest(PEER_C, manifest.artifact_uid, NOW_MS)
            .unwrap_err(),
        ArtifactError::Forbidden
    );
    let mut wire_bytes = Vec::new();
    let mut stager = ArtifactStager::with_default_quota(dst.path(), PEER_B).unwrap();

    // Secret env var override is also refused; clean env contains zero host secrets.
    let mut bad_env = BTreeMap::new();
    bad_env.insert("ANTHROPIC_API_KEY".into(), "sk-test".into());
    assert_eq!(
        stager
            .fetch_and_stage(&manifest, NOW_MS, &bad_env, |p, off, max| {
                publisher.serve_chunk(PEER_B, manifest.artifact_uid, p, off, max, NOW_MS)
            })
            .unwrap_err()
            .code(),
        "excluded_secret"
    );

    let prepared = stager
        .fetch_and_stage(&manifest, NOW_MS, &BTreeMap::new(), |p, off, max| {
            let chunk =
                publisher.serve_chunk(PEER_B, manifest.artifact_uid, p, off, max, NOW_MS)?;
            wire_bytes.extend_from_slice(&serde_json::to_vec(&chunk).unwrap());
            Ok(chunk)
        })
        .unwrap();

    let wire_text = String::from_utf8_lossy(&wire_bytes);
    assert!(!wire_text.contains("DO_NOT_LEAK"));
    assert!(!wire_text.contains("PRIVATE_KEY_BLOB"));
    assert!(!wire_text.contains("CLUSTER_SECRET"));
    assert!(!prepared.env.contains_key("PATH"));
    assert_eq!(
        prepared
            .env
            .get("POIMEN_INPUT_REVISION")
            .map(String::as_str),
        Some("rev-1")
    );
    assert_eq!(
        fs::read(prepared.attempt_dir.join("data/sample.csv")).unwrap(),
        b"x,y\n1,2\n"
    );
    // Private 0700 attempt directory and 0600 staged file.
    assert_eq!(
        fs::metadata(&prepared.attempt_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(prepared.attempt_dir.join("data/sample.csv"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    // Destination with a DIFFERENT input_revision is blocked before startup.
    let err_rev = stager
        .verify_existing(attempt, "rev-2", &manifest.sha256)
        .unwrap_err();
    assert_eq!(err_rev.code(), "input_mismatch");

    // Destination with modified file bytes is blocked before startup (even on same revision).
    fs::write(
        prepared.attempt_dir.join("data/sample.csv"),
        b"x,y\n1,999\n",
    )
    .unwrap();
    let err_tampered = stager
        .fetch_and_stage(&manifest, NOW_MS, &BTreeMap::new(), |p, off, max| {
            publisher.serve_chunk(PEER_B, manifest.artifact_uid, p, off, max, NOW_MS)
        })
        .unwrap_err();
    assert_eq!(err_tampered.code(), "input_mismatch");

    // Restore exact bytes -> passes again; then drop an extra stray file -> blocked!
    fs::write(prepared.attempt_dir.join("data/sample.csv"), b"x,y\n1,2\n").unwrap();
    assert!(
        stager
            .verify_existing(attempt, "rev-1", &manifest.sha256)
            .unwrap()
    );
    fs::write(prepared.attempt_dir.join("stray.txt"), b"unexpected").unwrap();
    assert_eq!(
        stager
            .verify_existing(attempt, "rev-1", &manifest.sha256)
            .unwrap_err()
            .code(),
        "input_mismatch"
    );
}

/// Acceptance #2: Resume transfer by confirmed block offset (32 KiB chunks) after mid-file
/// interruption without re-fetching earlier blocks, and reject path escapes, symlinks, corrupted
/// data/hashes, and exhausted quota.
#[test]
fn resumes_by_block_and_rejects_escapes_symlinks_corruption_and_quota() {
    let src = TempDir::new("src-resume");
    let dst = TempDir::new("dst-resume");

    // 90 KiB payload -> 3 chunks (32 KiB + 32 KiB + 26 KiB).
    let payload: Vec<u8> = (0..(90 * 1024)).map(|i| ((i * 31) % 251) as u8).collect();
    fs::create_dir_all(src.path().join("inputs")).unwrap();
    fs::write(src.path().join("inputs/series.bin"), &payload).unwrap();

    // Also create both a leaf symlink and an intermediate directory symlink pointing outside root.
    let outside = TempDir::new("outside");
    fs::write(outside.path().join("escape.txt"), b"outside-data").unwrap();
    symlink(
        outside.path().join("escape.txt"),
        src.path().join("inputs/link.txt"),
    )
    .unwrap();
    symlink(outside.path(), src.path().join("inputs/dirlink")).unwrap();

    let mut publisher = ArtifactPublisher::new();
    let attempt = Uuid::now_v7();

    // Path escapes and symlinks (both leaf and intermediate directory) are refused on publish.
    for bad in [
        "../outside.txt",
        "/etc/passwd",
        "inputs/../escape.txt",
        "inputs\\win.txt",
        ".git/config",
        "inputs/link.txt",
        "inputs/dirlink/escape.txt",
    ] {
        let err = publisher
            .publish(src.path(), req(attempt, "rev-1", PEER_B), &[bad.into()])
            .unwrap_err();
        assert_eq!(err.code(), "unsafe_path", "{bad}: {err:?}");
    }

    let manifest = publisher
        .publish(
            src.path(),
            req(attempt, "rev-1", PEER_B),
            &["inputs/series.bin".into()],
        )
        .unwrap();

    // 1. Quota exhausted -> rejected BEFORE fetching any chunk or writing any data.
    let mut tiny_stager = ArtifactStager::new(dst.path().join("tiny"), PEER_B, 40 * 1024).unwrap();
    let quota_fetches = Cell::new(0usize);
    let quota_err = tiny_stager
        .fetch_and_stage(&manifest, NOW_MS, &BTreeMap::new(), |p, off, max| {
            quota_fetches.set(quota_fetches.get() + 1);
            publisher.serve_chunk(PEER_B, manifest.artifact_uid, p, off, max, NOW_MS)
        })
        .unwrap_err();
    assert_eq!(quota_err.code(), "quota_exceeded");
    assert_eq!(
        quota_fetches.get(),
        0,
        "upfront quota check must refuse transfer before fetching any chunk"
    );
    assert!(
        !tiny_stager
            .attempt_dir(attempt)
            .join("inputs/series.bin")
            .exists()
    );

    // 2. Mid-transfer interruption after chunk 1 (offset 0, 32 KiB) -> second call resumes at
    // offset 32768 without re-requesting offset 0!
    let mut stager = ArtifactStager::new(dst.path().join("ok"), PEER_B, 256 * 1024).unwrap();
    let seen_offsets = std::cell::RefCell::new(Vec::<u64>::new());
    let calls = Cell::new(0usize);
    let interrupted = stager
        .fetch_and_stage(&manifest, NOW_MS, &BTreeMap::new(), |p, off, max| {
            seen_offsets.borrow_mut().push(off);
            let n = calls.get();
            calls.set(n + 1);
            if n == 1 {
                return Err(ArtifactError::Io(
                    "simulated network cut after chunk 0".into(),
                ));
            }
            publisher.serve_chunk(PEER_B, manifest.artifact_uid, p, off, max, NOW_MS)
        })
        .unwrap_err();
    assert_eq!(interrupted.code(), "io_error");
    assert_eq!(*seen_offsets.borrow(), vec![0, 32 * 1024]);
    // Target file must NOT exist yet before full verification & rename.
    assert!(
        !stager
            .attempt_dir(attempt)
            .join("inputs/series.bin")
            .exists()
    );

    // Resume: must start directly at 32768, then 65536, and finish cleanly.
    seen_offsets.borrow_mut().clear();
    let prepared = stager
        .fetch_and_stage(&manifest, NOW_MS, &BTreeMap::new(), |p, off, max| {
            seen_offsets.borrow_mut().push(off);
            publisher.serve_chunk(PEER_B, manifest.artifact_uid, p, off, max, NOW_MS)
        })
        .unwrap();
    assert_eq!(*seen_offsets.borrow(), vec![32 * 1024, 64 * 1024]);
    assert_eq!(
        fs::read(prepared.attempt_dir.join("inputs/series.bin")).unwrap(),
        payload
    );

    // 3. Corrupted chunk bytes -> HashMismatch, partial temp deleted, final file NEVER created.
    let corrupt_attempt = Uuid::now_v7();
    let corrupt_manifest = publisher
        .publish(
            src.path(),
            req(corrupt_attempt, "rev-1", PEER_B),
            &["inputs/series.bin".into()],
        )
        .unwrap();
    let mut corrupt_stager =
        ArtifactStager::new(dst.path().join("corrupt"), PEER_B, 256 * 1024).unwrap();
    let err = corrupt_stager
        .fetch_and_stage(
            &corrupt_manifest,
            NOW_MS,
            &BTreeMap::new(),
            |p, off, max| {
                let mut chunk = publisher.serve_chunk(
                    PEER_B,
                    corrupt_manifest.artifact_uid,
                    p,
                    off,
                    max,
                    NOW_MS,
                )?;
                if off == 32 * 1024 {
                    let mut bytes = chunk.bytes().unwrap();
                    bytes[0] ^= 0xFF;
                    chunk.data = ArtifactChunk::encode(&bytes);
                }
                Ok(chunk)
            },
        )
        .unwrap_err();
    assert_eq!(err.code(), "hash_mismatch");
    assert!(
        !corrupt_stager
            .attempt_dir(corrupt_attempt)
            .join("inputs/series.bin")
            .exists()
    );

    // 4. Forged manifest with escape path -> rejected at manifest validation before fetching.
    let mut forged = manifest.clone();
    forged.entries[0].path = "../escape.bin".into();
    forged.sha256 = manifest_digest(&forged.entries);
    let err = corrupt_stager
        .fetch_and_stage(&forged, NOW_MS, &BTreeMap::new(), |_, _, _| {
            panic!("must not fetch for unsafe manifest path")
        })
        .unwrap_err();
    assert_eq!(err.code(), "unsafe_path");
}
