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

-- Managed runs share the versioned projection and its journal. Historical
-- attempts remain readable, but only one can hold a node at a time.
CREATE INDEX IF NOT EXISTS execution_members ON resources(json_extract(spec,'$.run_uid'),kind,phase)
    WHERE json_extract(spec,'$.poimen_lifecycle')='v1';
CREATE UNIQUE INDEX IF NOT EXISTS one_active_attempt ON resources(
    json_extract(spec,'$.run_uid'),json_extract(spec,'$.body.node_uid'))
    WHERE json_extract(spec,'$.poimen_lifecycle')='v1' AND kind='Attempt'
    AND phase IN ('working','cancel_pending');
CREATE UNIQUE INDEX IF NOT EXISTS one_accepted_result ON resources(
    json_extract(spec,'$.run_uid'),json_extract(spec,'$.body.node_uid'))
    WHERE json_extract(spec,'$.poimen_lifecycle')='v1' AND kind='Result';
-- Placement offers (P16a, #161, A10/A15): at most one active Assignment per
-- (run_uid, node_uid) regardless of destination or concurrent placement races.
CREATE UNIQUE INDEX IF NOT EXISTS one_active_assignment ON resources(
    json_extract(spec,'$.run_uid'),json_extract(spec,'$.node_uid'))
    WHERE json_extract(spec,'$.poimen_assignment')='v1' AND kind='Assignment'
    AND phase IN ('offered','claimed','committed','cancel_pending');

-- Launch authorization is never derived from a public Task or Run document.
CREATE TABLE IF NOT EXISTS managed_patterns (
    run_uid TEXT PRIMARY KEY,
    profile TEXT NOT NULL CHECK(json_valid(profile))
) STRICT;
CREATE TABLE IF NOT EXISTS pattern_outputs (
    attempt_uid TEXT PRIMARY KEY,
    run_uid TEXT NOT NULL,
    format TEXT NOT NULL,
    input_revision TEXT NOT NULL,
    payload TEXT NOT NULL,
    sha256 TEXT NOT NULL
) STRICT;
-- Text stays out of the workspace-wide resources and List/Watch frames.
CREATE TABLE IF NOT EXISTS pattern_questions (
    uid TEXT PRIMARY KEY,
    run_uid TEXT NOT NULL,
    attempt_uid TEXT NOT NULL,
    prompt TEXT NOT NULL,
    answer TEXT
) STRICT;
CREATE INDEX IF NOT EXISTS questions_run ON pattern_questions(run_uid);
CREATE UNIQUE INDEX IF NOT EXISTS pending_question ON pattern_questions(attempt_uid) WHERE answer IS NULL;
CREATE INDEX IF NOT EXISTS managed_output_run ON pattern_outputs(run_uid);
CREATE INDEX IF NOT EXISTS active_patterns ON resources(phase,uid)
    WHERE kind='Run' AND phase IN ('queued','working','waiting','cancel_pending');
