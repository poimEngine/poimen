CREATE TABLE IF NOT EXISTS library_permissions (
    peer TEXT NOT NULL, scope TEXT NOT NULL,
    can_read BOOLEAN NOT NULL, can_write BOOLEAN NOT NULL,
    can_execute BOOLEAN NOT NULL, remote_account BOOLEAN NOT NULL,
    PRIMARY KEY (peer, scope)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS library_revisions_mesh (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    scope TEXT NOT NULL, id TEXT NOT NULL, pattern TEXT NOT NULL,
    head BOOLEAN NOT NULL, manifest TEXT NOT NULL,
    UNIQUE(scope, id)
);
CREATE INDEX IF NOT EXISTS library_mesh_heads ON library_revisions_mesh(scope, pattern, head);
CREATE INDEX IF NOT EXISTS library_mesh_page ON library_revisions_mesh(scope, seq);

CREATE TABLE IF NOT EXISTS library_mesh_blobs (
    scope TEXT NOT NULL, digest TEXT NOT NULL, size INTEGER NOT NULL,
    PRIMARY KEY(scope, digest)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS library_mesh_pending (
    principal TEXT NOT NULL, scope TEXT NOT NULL, id TEXT NOT NULL,
    manifest TEXT NOT NULL, reserved INTEGER NOT NULL, content BLOB NOT NULL,
    PRIMARY KEY(principal, scope, id)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS library_mesh_cache (
    peer TEXT NOT NULL, scope TEXT NOT NULL, status TEXT NOT NULL,
    PRIMARY KEY(peer, scope)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS library_mesh_bindings (
    scope TEXT PRIMARY KEY, local_scope TEXT UNIQUE NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS library_mesh_watermarks (
    scope TEXT PRIMARY KEY, sequence INTEGER NOT NULL
) WITHOUT ROWID;

-- A local Git ingestion and an independently received snapshot can give the
-- same logical edit different UUIDs. Preserve both lookup IDs and one revision.
CREATE TABLE IF NOT EXISTS library_mesh_aliases (
    scope TEXT NOT NULL, alias TEXT NOT NULL, canonical TEXT NOT NULL,
    manifest TEXT NOT NULL, PRIMARY KEY(scope,alias)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS library_mesh_patterns (
    scope TEXT NOT NULL, alias TEXT NOT NULL, canonical TEXT NOT NULL,
    PRIMARY KEY(scope,alias)
) WITHOUT ROWID;

-- The authenticated origin owns this attempt. Only the bounded request digest
-- and the destination's reply are retained; context bytes stay in the grant.
CREATE TABLE IF NOT EXISTS library_dispatch (
    attempt TEXT PRIMARY KEY, peer TEXT NOT NULL, assignment TEXT NOT NULL,
    fence INTEGER NOT NULL, fingerprint TEXT NOT NULL, node TEXT NOT NULL, expires INTEGER NOT NULL,
    cancelled BOOLEAN NOT NULL DEFAULT 0, reply TEXT,
    UNIQUE(peer,assignment)
);

-- Use the library collector's ordinary source ownership mechanism.
CREATE TRIGGER IF NOT EXISTS mesh_pin_source AFTER INSERT ON library_mesh_blobs
BEGIN
    INSERT OR IGNORE INTO flow_source_owners(owner,digest) VALUES('mesh:' || NEW.scope,NEW.digest);
END;
INSERT OR IGNORE INTO flow_source_owners SELECT 'mesh:' || scope,digest FROM library_mesh_blobs;
DROP TRIGGER IF EXISTS mesh_refuse_stale_file;
DROP TRIGGER IF EXISTS mesh_retain_replica_source;
