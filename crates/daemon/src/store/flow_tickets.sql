CREATE TABLE IF NOT EXISTS flow_schedules (
    run_uid TEXT PRIMARY KEY REFERENCES event_pattern_runs(run_uid),
    no_worktree INTEGER NOT NULL, command TEXT, plan_hash TEXT NOT NULL,
    max_ready INTEGER NOT NULL CHECK(max_ready>0), max_concurrent INTEGER NOT NULL CHECK(max_concurrent>0)
) STRICT;
CREATE TABLE IF NOT EXISTS flow_tickets (
    attempt_uid TEXT PRIMARY KEY, run_uid TEXT NOT NULL REFERENCES flow_schedules(run_uid),
    node_id TEXT NOT NULL, replica_index INTEGER NOT NULL, agent_name TEXT NOT NULL,
    starter INTEGER NOT NULL, state TEXT NOT NULL DEFAULT 'dormant'
        CHECK(state IN ('dormant','ready','dispatching','started','uncertain','failed','cancelled')),
    ready_at_ms INTEGER, reason TEXT, retry_after_ms INTEGER NOT NULL DEFAULT 0,
    UNIQUE(run_uid,node_id,replica_index)
) STRICT;
CREATE INDEX IF NOT EXISTS idx_flow_ticket_active ON flow_tickets(run_uid,state);
CREATE INDEX IF NOT EXISTS idx_flow_ticket_due ON flow_tickets(state,ready_at_ms,retry_after_ms) WHERE state IN ('dormant','ready');
CREATE INDEX IF NOT EXISTS idx_flow_lease_consumer ON bus_group_leases(consumer,topic);
CREATE TRIGGER IF NOT EXISTS cancel_future_flow_tickets AFTER UPDATE OF state ON event_pattern_runs
WHEN NEW.state IN ('done','stopped','failed')
BEGIN
    UPDATE flow_tickets SET state='cancelled', reason=NEW.state WHERE run_uid=NEW.run_uid AND state IN ('dormant','ready','dispatching');
END;
CREATE TABLE IF NOT EXISTS flow_routes (
    topic TEXT PRIMARY KEY REFERENCES bus_topics(topic),
    run_uid TEXT NOT NULL REFERENCES flow_schedules(run_uid),
    destination TEXT NOT NULL,
    kind TEXT NOT NULL,
    format TEXT NOT NULL,
    channel TEXT NOT NULL,
    request_topic TEXT REFERENCES bus_topics(topic),
    timeout_secs INTEGER,
    descriptor TEXT NOT NULL
) STRICT;
CREATE INDEX IF NOT EXISTS idx_flow_inputs ON flow_routes(run_uid,destination,kind);
CREATE TABLE IF NOT EXISTS flow_consultations (
    request_uid TEXT PRIMARY KEY REFERENCES bus_partition_messages(message_uid),
    run_uid TEXT NOT NULL REFERENCES flow_schedules(run_uid), reply_topic TEXT NOT NULL,
    due_ms INTEGER NOT NULL, state TEXT NOT NULL CHECK(state IN ('waiting','answered','expired'))
) STRICT;
CREATE INDEX IF NOT EXISTS idx_flow_consult_due ON flow_consultations(due_ms) WHERE state='waiting';
CREATE TRIGGER IF NOT EXISTS register_flow_consult AFTER INSERT ON bus_partition_messages
BEGIN
    INSERT INTO flow_consultations(request_uid,run_uid,reply_topic,due_ms,state)
    SELECT NEW.message_uid,run_uid,topic,NEW.created_at_ms + timeout_secs*1000,'waiting'
    FROM flow_routes WHERE request_topic=NEW.topic;
    UPDATE flow_consultations SET state='answered' WHERE request_uid=NEW.subtask_key
        AND reply_topic=NEW.topic AND state='waiting';
END;
CREATE INDEX IF NOT EXISTS idx_flow_reply_topic ON flow_routes(request_topic) WHERE request_topic IS NOT NULL;
CREATE TABLE IF NOT EXISTS flow_completions (
    attempt_uid TEXT PRIMARY KEY REFERENCES flow_tickets(attempt_uid), summary TEXT NOT NULL, finished_at_ms INTEGER NOT NULL
) STRICT;
CREATE TABLE IF NOT EXISTS flow_run_origins (
    receipt INTEGER PRIMARY KEY AUTOINCREMENT,
    run_uid TEXT NOT NULL UNIQUE REFERENCES event_pattern_runs(run_uid),
    principal TEXT NOT NULL,
    request_id TEXT NOT NULL,
    scope TEXT NOT NULL,
    pattern_id TEXT NOT NULL,
    revision TEXT NOT NULL REFERENCES flow_revisions(rev),
    input_revision TEXT NOT NULL,
    fingerprint TEXT NOT NULL,
    UNIQUE(principal,request_id)
) STRICT;
CREATE TABLE IF NOT EXISTS flow_observed_limits (
    run_uid TEXT PRIMARY KEY REFERENCES flow_schedules(run_uid),
    max_ready INTEGER NOT NULL CHECK(max_ready>0)
) STRICT;
CREATE TABLE IF NOT EXISTS flow_native_attempts (
    attempt_uid TEXT PRIMARY KEY REFERENCES flow_tickets(attempt_uid),
    thread_uid TEXT NOT NULL UNIQUE REFERENCES threads(uid), backend TEXT NOT NULL,
    seed TEXT NOT NULL, closed INTEGER NOT NULL DEFAULT 0, next_poll_ms INTEGER NOT NULL DEFAULT 0
) STRICT;
CREATE TABLE IF NOT EXISTS flow_native_turns (
    request_uid TEXT PRIMARY KEY, attempt_uid TEXT NOT NULL REFERENCES flow_native_attempts(attempt_uid),
    prompt TEXT NOT NULL,
    phase TEXT NOT NULL CHECK(phase IN ('offered','sent','applied','failed'))
) STRICT;
CREATE UNIQUE INDEX IF NOT EXISTS flow_native_active_turn ON flow_native_turns(attempt_uid) WHERE phase IN ('offered','sent');
CREATE TABLE IF NOT EXISTS flow_native_output_refs (
    message_uid TEXT PRIMARY KEY REFERENCES bus_partition_messages(message_uid) ON DELETE CASCADE,
    attempt_uid TEXT NOT NULL REFERENCES flow_native_attempts(attempt_uid),
    turn_uid TEXT NOT NULL REFERENCES flow_native_turns(request_uid),
    sha256 TEXT NOT NULL
) STRICT;
CREATE INDEX IF NOT EXISTS native_outputs_by_attempt ON flow_native_output_refs(attempt_uid);
CREATE TABLE IF NOT EXISTS flow_native_seen (
    attempt_uid TEXT NOT NULL REFERENCES flow_native_attempts(attempt_uid),
    message_uid TEXT NOT NULL REFERENCES bus_partition_messages(message_uid),
    PRIMARY KEY(attempt_uid,message_uid)
) STRICT;
CREATE TABLE IF NOT EXISTS flow_native_paths (
    attempt_uid TEXT PRIMARY KEY REFERENCES flow_tickets(attempt_uid), cwd TEXT
) STRICT;
CREATE TABLE IF NOT EXISTS flow_native_final_review (
    attempt_uid TEXT PRIMARY KEY REFERENCES flow_native_attempts(attempt_uid),
    notified INTEGER NOT NULL DEFAULT 0
) STRICT;
CREATE TRIGGER IF NOT EXISTS wake_native_turn AFTER INSERT ON thread_events
WHEN json_extract(NEW.change,'$.op')='turn_ended'
BEGIN
    UPDATE flow_native_attempts SET next_poll_ms=0 WHERE thread_uid=NEW.thread_uid AND closed=0;
END;
CREATE TRIGGER IF NOT EXISTS wake_native_delivery AFTER INSERT ON bus_partition_messages
BEGIN
    UPDATE flow_native_attempts SET next_poll_ms=0 WHERE attempt_uid IN (
        SELECT t.attempt_uid FROM flow_routes f JOIN flow_tickets t ON t.run_uid=f.run_uid AND t.node_id=f.destination
        WHERE f.topic=NEW.topic
    ) AND closed=0;
END;

CREATE TABLE IF NOT EXISTS flow_remote_attempts (
    ticket TEXT PRIMARY KEY REFERENCES flow_tickets(attempt_uid),
    context_attempt TEXT NOT NULL UNIQUE, assignment TEXT NOT NULL UNIQUE,
    node TEXT NOT NULL, confirmation TEXT NOT NULL, ceiling TEXT NOT NULL,
    phase TEXT NOT NULL DEFAULT 'waiting' CHECK(phase IN ('waiting','dispatching','running','cancelling','cancelled','finished','uncertain')),
    due INTEGER NOT NULL DEFAULT 0
) STRICT;
CREATE INDEX IF NOT EXISTS idx_flow_remote_due ON flow_remote_attempts(phase,due);

CREATE TABLE IF NOT EXISTS flow_remote_results (
    context_attempt TEXT PRIMARY KEY REFERENCES flow_remote_attempts(context_attempt),
    result_uid TEXT NOT NULL UNIQUE, body TEXT NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS flow_remote_policies(
    ticket TEXT PRIMARY KEY REFERENCES flow_remote_attempts(ticket), policy TEXT NOT NULL,
    local_owned INTEGER NOT NULL DEFAULT 0
) STRICT;
