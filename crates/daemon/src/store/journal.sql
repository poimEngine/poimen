-- The authoritative history and materialized tables share a single WAL commit.
CREATE TABLE IF NOT EXISTS event_log (
    position INTEGER PRIMARY KEY,
    entity TEXT NOT NULL,
    row_key TEXT NOT NULL CHECK(json_valid(row_key)),
    op TEXT NOT NULL CHECK(op IN ('put','remove')),
    body TEXT NOT NULL CHECK(json_valid(body))
) STRICT;
CREATE INDEX IF NOT EXISTS event_lookup ON event_log(entity,row_key,position);
CREATE TRIGGER IF NOT EXISTS log_no_update BEFORE UPDATE ON event_log
BEGIN SELECT RAISE(ABORT,'append_only'); END;
CREATE TRIGGER IF NOT EXISTS log_no_delete BEFORE DELETE ON event_log
BEGIN SELECT RAISE(ABORT,'append_only'); END;
CREATE TRIGGER IF NOT EXISTS log_no_replace BEFORE INSERT ON event_log
WHEN NEW.position != -1 AND NEW.position <= coalesce((SELECT max(position) FROM event_log),0)
BEGIN SELECT RAISE(ABORT,'append_only'); END;

CREATE TABLE IF NOT EXISTS stream_head (
    origin TEXT PRIMARY KEY,
    incarnation TEXT NOT NULL,
    seq INTEGER NOT NULL CHECK(seq>=0),
    floor INTEGER NOT NULL CHECK(floor BETWEEN 0 AND seq)
) STRICT;
CREATE TABLE IF NOT EXISTS changes (
    origin TEXT NOT NULL,
    incarnation TEXT NOT NULL,
    seq INTEGER NOT NULL CHECK(seq>0),
    op TEXT NOT NULL CHECK(op IN ('added','modified','deleted')),
    uid TEXT NOT NULL,
    resource_version INTEGER NOT NULL,
    generation INTEGER NOT NULL,
    before_doc TEXT CHECK(json_valid(before_doc)),
    after_doc TEXT CHECK(json_valid(after_doc)),
    created_at INTEGER NOT NULL,
    PRIMARY KEY(origin,incarnation,seq)
) STRICT;
CREATE TABLE IF NOT EXISTS effects (
    actor TEXT NOT NULL,
    request_id TEXT NOT NULL,
    args_digest TEXT NOT NULL,
    state TEXT NOT NULL CHECK(state IN ('pending','ambiguous','done','failed')),
    receipt TEXT CHECK(json_valid(receipt)),
    PRIMARY KEY(actor,request_id)
) STRICT;
CREATE TABLE IF NOT EXISTS outbox (
    message_uid TEXT NOT NULL,
    sender TEXT NOT NULL,
    target TEXT NOT NULL,
    ordinal INTEGER NOT NULL,
    payload_ref TEXT NOT NULL,
    PRIMARY KEY(message_uid,target),
    UNIQUE(sender,target,ordinal)
) STRICT;

CREATE TRIGGER IF NOT EXISTS added_change AFTER INSERT ON resources BEGIN
    INSERT INTO stream_head VALUES(NEW.owner_machine,lower(hex(randomblob(16))),1,0)
        ON CONFLICT(origin) DO UPDATE SET seq=seq+1;
    INSERT INTO changes SELECT origin,incarnation,seq,'added',NEW.uid,NEW.resource_version,
        NEW.generation,NULL,NEW.document,CAST(unixepoch('subsec')*1000 AS INTEGER)
        FROM stream_head WHERE origin=NEW.owner_machine;
END;
CREATE TRIGGER IF NOT EXISTS modified_change AFTER UPDATE ON resources BEGIN
    UPDATE stream_head SET seq=seq+1 WHERE origin=NEW.owner_machine;
    INSERT INTO changes SELECT origin,incarnation,seq,'modified',NEW.uid,NEW.resource_version,
        NEW.generation,OLD.document,NEW.document,CAST(unixepoch('subsec')*1000 AS INTEGER)
        FROM stream_head WHERE origin=NEW.owner_machine;
END;
CREATE TRIGGER IF NOT EXISTS deleted_change AFTER DELETE ON resources BEGIN
    UPDATE stream_head SET seq=seq+1 WHERE origin=OLD.owner_machine;
    INSERT INTO changes SELECT origin,incarnation,seq,'deleted',OLD.uid,OLD.resource_version+1,
        OLD.generation,OLD.document,NULL,CAST(unixepoch('subsec')*1000 AS INTEGER)
        FROM stream_head WHERE origin=OLD.owner_machine;
END;

-- Local signing material is never part of event_log or restored from peers.
CREATE TABLE IF NOT EXISTS watch_key (
    id INTEGER PRIMARY KEY CHECK(id=1),
    secret BLOB NOT NULL CHECK(length(secret)=32)
) STRICT;
INSERT OR IGNORE INTO watch_key VALUES(1,randomblob(32));

-- Old receipts can be recovered without a digest. New creates commit both rows together.
CREATE TABLE IF NOT EXISTS create_digests (
    request_id TEXT PRIMARY KEY,
    args_digest TEXT NOT NULL CHECK(length(args_digest)=64)
) STRICT;

-- Only the caller holds the arguments. A queued retry has to supply them again.
CREATE TABLE IF NOT EXISTS capacity_queue (
    position INTEGER PRIMARY KEY,
    attempt_uid TEXT NOT NULL UNIQUE,
    request_id TEXT UNIQUE,
    args_digest TEXT NOT NULL CHECK(length(args_digest)=64),
    deadline_ms INTEGER NOT NULL
) STRICT;
CREATE TABLE IF NOT EXISTS session_attempts (
    attempt_uid TEXT PRIMARY KEY,
    session_id INTEGER NOT NULL UNIQUE CHECK(session_id>0),
    request_id TEXT UNIQUE,
    role TEXT NOT NULL CHECK(role IN ('lead','active','worker','idle')),
    bytes INTEGER NOT NULL CHECK(bytes>0),
    topology TEXT NOT NULL CHECK(json_valid(topology)),
    state TEXT NOT NULL CHECK(state IN ('reserved','spawned','running','released')),
    holder_pid INTEGER,
    birth TEXT,
    child_pid INTEGER,
    CHECK((holder_pid IS NULL) = (birth IS NULL)),
    CHECK(state IN ('reserved','released') OR holder_pid>0 AND holder_pid IS NOT NULL),
    CHECK(state<>'running' OR child_pid IS NOT NULL AND child_pid>0)
) STRICT;
CREATE INDEX IF NOT EXISTS pending_attempts ON session_attempts(session_id) WHERE state<>'released';
