CREATE TABLE IF NOT EXISTS flow_sources (
    digest TEXT PRIMARY KEY,
    source TEXT NOT NULL,
    length INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS flow_revisions (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    scope TEXT NOT NULL, id TEXT NOT NULL, rev TEXT UNIQUE NOT NULL,
    parent TEXT, name TEXT NOT NULL, format TEXT NOT NULL,
    digest TEXT NOT NULL REFERENCES flow_sources(digest), length INTEGER NOT NULL,
    deleted INTEGER NOT NULL, tags TEXT NOT NULL, roles TEXT NOT NULL,
    schema_version INTEGER NOT NULL, created_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS flow_history ON flow_revisions(scope,id,seq);
CREATE INDEX IF NOT EXISTS flow_changes ON flow_revisions(scope,seq);
CREATE TABLE IF NOT EXISTS flow_heads (
    scope TEXT NOT NULL, id TEXT NOT NULL, rev TEXT NOT NULL REFERENCES flow_revisions(rev),
    name TEXT NOT NULL, deleted INTEGER NOT NULL, PRIMARY KEY(scope,id)
);
CREATE UNIQUE INDEX IF NOT EXISTS flow_names ON flow_heads(scope,name) WHERE deleted=0;
CREATE TABLE IF NOT EXISTS flow_projections (
    scope TEXT NOT NULL, name TEXT NOT NULL, format TEXT NOT NULL,
    prior TEXT, target TEXT REFERENCES flow_sources(digest), PRIMARY KEY(scope,name,format)
);
CREATE TABLE IF NOT EXISTS flow_pins (
    owner TEXT NOT NULL, revision TEXT NOT NULL REFERENCES flow_revisions(rev),
    PRIMARY KEY(owner,revision)
);
CREATE TABLE IF NOT EXISTS flow_watermarks (
    scope TEXT PRIMARY KEY, floor INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS flow_limits (
    scope TEXT PRIMARY KEY, history_days INTEGER NOT NULL, max_bytes INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS flow_peer_cursors (
    scope TEXT NOT NULL, peer TEXT NOT NULL, acknowledged INTEGER NOT NULL,
    expires_ms INTEGER NOT NULL, PRIMARY KEY(scope,peer)
);
CREATE INDEX IF NOT EXISTS flow_scoped_sources ON flow_revisions(scope,digest);
CREATE INDEX IF NOT EXISTS flow_revision_sources ON flow_revisions(digest);
CREATE TABLE IF NOT EXISTS flow_discovery (scope TEXT PRIMARY KEY);
CREATE TABLE IF NOT EXISTS flow_limit_overrides (
    scope TEXT PRIMARY KEY, history_days INTEGER NOT NULL, max_bytes INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS flow_source_owners (
    owner TEXT NOT NULL, digest TEXT NOT NULL REFERENCES flow_sources(digest),
    PRIMARY KEY(owner,digest)
);
CREATE INDEX IF NOT EXISTS flow_source_owners_by_digest ON flow_source_owners(digest);
CREATE TABLE IF NOT EXISTS flow_output_blobs (
    scope TEXT NOT NULL, digest TEXT NOT NULL, length INTEGER NOT NULL, last_used INTEGER NOT NULL,
    PRIMARY KEY(scope,digest)
);
CREATE INDEX IF NOT EXISTS flow_output_retention ON flow_output_blobs(scope,last_used);
CREATE TABLE IF NOT EXISTS flow_output_refs (
    attempt TEXT PRIMARY KEY, scope TEXT NOT NULL, digest TEXT NOT NULL, run TEXT NOT NULL,
    FOREIGN KEY(scope,digest) REFERENCES flow_output_blobs(scope,digest)
);
CREATE INDEX IF NOT EXISTS flow_output_owners ON flow_output_refs(scope,digest);
CREATE INDEX IF NOT EXISTS flow_output_runs ON flow_output_refs(run);
CREATE TABLE IF NOT EXISTS flow_bundled_catalog (
    singleton INTEGER PRIMARY KEY CHECK(singleton = 1), digest TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS flow_gallery_sources (
    digest TEXT NOT NULL REFERENCES flow_sources(digest) ON DELETE CASCADE,
    format TEXT NOT NULL, event_driven INTEGER NOT NULL, summary TEXT NOT NULL,
    PRIMARY KEY(digest,format)
);
