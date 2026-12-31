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
