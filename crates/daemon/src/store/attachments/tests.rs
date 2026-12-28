use super::*;
use std::fs;
use std::os::unix::fs::DirBuilderExt;

const BLOCK: u64 = 32 * 1024;
const LIMITS: AttachmentLimits = AttachmentLimits {
    file: 2 * BLOCK,
    message: 3 * BLOCK,
    user: 4 * BLOCK,
};

fn actor() -> ActorId {
    ActorId::parse("client:1").unwrap()
}

fn upload(bytes: &[u8]) -> AttachmentUpload {
    AttachmentUpload {
        uid: Uuid::now_v7(),
        message_uid: Uuid::now_v7(),
        size: bytes.len() as u64,
        sha256: Sha256::digest(bytes).into(),
    }
}

fn store(conn: Connection) -> Store {
    Store::initialize(&conn).unwrap();
    Store {
        conn,
        _writer: fs::File::open(std::env::temp_dir()).unwrap(),
        mailbox_writes: Default::default(),
    }
}

fn memory() -> Store {
    store(Connection::open_in_memory().unwrap())
}

fn counts(s: &Store) -> (usize, usize) {
    s.conn.query_row(
        "SELECT (SELECT count(*) FROM pending_attachments), (SELECT count(*) FROM attachment_blocks)",
        [], |r| Ok((r.get(0)?, r.get(1)?)),
    ).unwrap()
}

#[test]
fn confirmed_block_survives_reopen_and_final_ack_loss() {
    let dir = std::env::temp_dir().join(format!("attachment-{}", Uuid::now_v7()));
    fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    let open = || store(Connection::open(dir.join("state.db")).unwrap());
    let mut data = vec![3; BLOCK as usize];
    data.push(9);
    let spec = upload(&data);
    let mut s = open();
    assert_eq!(s.begin_attachment(&actor(), &spec, &LIMITS).unwrap(), 0);
    assert_eq!(
        s.append_attachment(&actor(), spec.uid, 0, &data[..BLOCK as usize])
            .unwrap(),
        BLOCK
    );
    drop(s);
    let mut s = open();
    assert_eq!(s.begin_attachment(&actor(), &spec, &LIMITS).unwrap(), BLOCK);
    assert_eq!(
        s.append_attachment(&actor(), spec.uid, BLOCK, &[9])
            .unwrap(),
        BLOCK + 1
    );
    drop(s);
    let mut s = open();
    assert_eq!(
        s.begin_attachment(&actor(), &spec, &LIMITS).unwrap(),
        BLOCK + 1
    );
    assert_eq!(counts(&s), (1, 2));
    drop(s);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn identity_and_metadata_cannot_be_substituted() {
    let mut s = memory();
    let mut spec = upload(b"ab");
    s.begin_attachment(&actor(), &spec, &LIMITS).unwrap();
    let other = ActorId::parse("client:2").unwrap();
    assert!(s.begin_attachment(&other, &spec, &LIMITS).is_err());
    assert!(s.append_attachment(&other, spec.uid, 0, b"ab").is_err());
    let message = spec.message_uid;
    spec.message_uid = Uuid::now_v7();
    assert!(s.begin_attachment(&actor(), &spec, &LIMITS).is_err());
    spec.message_uid = message;
    spec.size += 1;
    assert!(s.begin_attachment(&actor(), &spec, &LIMITS).is_err());
    spec.size -= 1;
    spec.sha256[0] ^= 1;
    assert!(s.begin_attachment(&actor(), &spec, &LIMITS).is_err());
    assert_eq!(counts(&s), (1, 0));
}

#[test]
fn rejects_gaps_short_oversized_and_trailing_blocks() {
    let mut s = memory();
    let bytes = vec![0; BLOCK as usize + 1];
    let spec = upload(&bytes);
    s.begin_attachment(&actor(), &spec, &LIMITS).unwrap();
    let full = &bytes[1..];
    for (offset, data) in [(0, &bytes[..]), (0, &bytes[..1]), (1, full), (0, &[][..])] {
        assert!(
            s.append_attachment(&actor(), spec.uid, offset, data)
                .is_err()
        );
        assert_eq!(counts(&s), (1, 0));
    }
    s.append_attachment(&actor(), spec.uid, 0, full).unwrap();
    assert!(s.append_attachment(&actor(), spec.uid, 0, full).is_err());
    s.append_attachment(&actor(), spec.uid, BLOCK, &[0])
        .unwrap();
    assert!(
        s.append_attachment(&actor(), spec.uid, spec.size, &[])
            .is_err()
    );
    assert_eq!(counts(&s), (1, 2));
}

#[test]
fn bad_first_block_discards_all_bytes_and_releases_quota() {
    let mut s = memory();
    let bytes = vec![0; BLOCK as usize + 1];
    let spec = upload(&bytes);
    s.begin_attachment(&actor(), &spec, &LIMITS).unwrap();
    s.append_attachment(&actor(), spec.uid, 0, &vec![1; BLOCK as usize])
        .unwrap();
    assert!(
        s.append_attachment(&actor(), spec.uid, BLOCK, &[0])
            .is_err()
    );
    assert_eq!(counts(&s), (0, 0));
    assert_eq!(s.begin_attachment(&actor(), &spec, &LIMITS).unwrap(), 0);
}

#[test]
fn reserves_declared_sizes_for_file_message_and_user() {
    let mut s = memory();
    let mut spec = upload(b"x");
    spec.size = 0;
    assert!(s.begin_attachment(&actor(), &spec, &LIMITS).is_err());
    spec.size = LIMITS.file + 1;
    assert!(s.begin_attachment(&actor(), &spec, &LIMITS).is_err());
    spec.size = LIMITS.file;
    s.begin_attachment(&actor(), &spec, &LIMITS).unwrap();
    spec.uid = Uuid::now_v7();
    assert!(s.begin_attachment(&actor(), &spec, &LIMITS).is_err());
    spec.message_uid = Uuid::now_v7();
    s.begin_attachment(&actor(), &spec, &LIMITS).unwrap();
    let other = ActorId::parse("client:2").unwrap();
    assert!(s.begin_attachment(&other, &upload(b"x"), &LIMITS).is_err());
    assert_eq!(counts(&s), (2, 0));
}

#[test]
fn expired_upload_cannot_continue_and_is_reclaimed_on_reservation() {
    let mut s = memory();
    let spec = upload(&vec![1; BLOCK as usize + 1]);
    s.begin_attachment(&actor(), &spec, &LIMITS).unwrap();
    s.append_attachment(&actor(), spec.uid, 0, &vec![1; BLOCK as usize])
        .unwrap();
    s.conn
        .execute("UPDATE pending_attachments SET expires_ms=0", [])
        .unwrap();
    assert!(
        s.append_attachment(&actor(), spec.uid, BLOCK, &[1])
            .is_err()
    );
    assert_eq!(s.begin_attachment(&actor(), &spec, &LIMITS).unwrap(), 0);
    assert_eq!(counts(&s), (1, 0));
}

#[test]
fn failed_ack_update_rolls_back_block() {
    let mut s = memory();
    let spec = upload(b"a");
    s.begin_attachment(&actor(), &spec, &LIMITS).unwrap();
    s.conn
        .execute_batch(
            "CREATE TRIGGER fail_update BEFORE UPDATE ON pending_attachments
        BEGIN SELECT RAISE(ABORT, 'simulated failure'); END;",
        )
        .unwrap();
    assert!(s.append_attachment(&actor(), spec.uid, 0, b"a").is_err());
    assert_eq!(counts(&s), (1, 0));
    s.conn.execute_batch("DROP TRIGGER fail_update").unwrap();
    assert_eq!(s.append_attachment(&actor(), spec.uid, 0, b"a").unwrap(), 1);
}
