-- Only the writer materializes these rows. Derive searchable fields from the
-- exact JSON document so a resource cannot disagree with its selectors.
CREATE TABLE IF NOT EXISTS resources (
    uid TEXT PRIMARY KEY,
    document TEXT NOT NULL CHECK (json_valid(document)),
    kind TEXT GENERATED ALWAYS AS (json_extract(document, '$.kind')) NOT NULL,
    owner_machine TEXT GENERATED ALWAYS AS (json_extract(document, '$.owner_machine')) NOT NULL,
    workspace TEXT GENERATED ALWAYS AS (json_extract(document, '$.workspace')) NOT NULL,
    name TEXT GENERATED ALWAYS AS (json_extract(document, '$.name')) NOT NULL,
    generation INTEGER GENERATED ALWAYS AS (json_extract(document, '$.generation')) NOT NULL,
    resource_version INTEGER GENERATED ALWAYS AS (json_extract(document, '$.resource_version')) NOT NULL,
    spec TEXT GENERATED ALWAYS AS (json_extract(document, '$.spec')) NOT NULL,
    status TEXT GENERATED ALWAYS AS (json_extract(document, '$.status')) NOT NULL,
    deletion_timestamp INTEGER GENERATED ALWAYS AS (json_extract(document, '$.deletion_timestamp')),
    finalizers TEXT GENERATED ALWAYS AS (json_extract(document, '$.finalizers')) NOT NULL,
    target TEXT GENERATED ALWAYS AS (json_extract(document, '$.spec.target')),
    phase TEXT GENERATED ALWAYS AS (json_extract(document, '$.status.phase')) NOT NULL,
    CHECK (uid IS json_extract(document, '$.uid')),
    CHECK (json_extract(document, '$.api_version') IS 'v2'),
    CHECK (generation > 0 AND resource_version >= generation),
    CHECK (json_type(document, '$.finalizers') IS 'array')
) STRICT;
CREATE INDEX IF NOT EXISTS resource_selector ON resources(kind, workspace, target, phase);
CREATE TABLE IF NOT EXISTS retired_resources (
    uid TEXT PRIMARY KEY,
    owner_machine TEXT NOT NULL,
    resource_version INTEGER NOT NULL
) STRICT;
CREATE TRIGGER IF NOT EXISTS resource_identity BEFORE INSERT ON resources
WHEN EXISTS(SELECT 1 FROM retired_resources WHERE uid=NEW.uid)
BEGIN
    SELECT RAISE(ABORT, 'uid_retired');
END;
CREATE TRIGGER IF NOT EXISTS resource_guard BEFORE UPDATE ON resources
WHEN NEW.uid <> OLD.uid OR NEW.kind <> OLD.kind OR NEW.owner_machine <> OLD.owner_machine
  OR NEW.workspace <> OLD.workspace OR NEW.resource_version <> OLD.resource_version + 1
  OR NEW.generation <> OLD.generation + (NEW.spec <> OLD.spec)
BEGIN
    SELECT RAISE(ABORT, 'invalid_resource_transition');
END;
CREATE TRIGGER IF NOT EXISTS resource_cleanup BEFORE DELETE ON resources
WHEN OLD.deletion_timestamp IS NULL OR json_array_length(OLD.finalizers) <> 0
BEGIN
    SELECT RAISE(ABORT, 'cleanup_required');
END;
CREATE TRIGGER IF NOT EXISTS resource_retired AFTER DELETE ON resources
BEGIN
    INSERT INTO retired_resources VALUES(OLD.uid, OLD.owner_machine, OLD.resource_version+1);
END;
