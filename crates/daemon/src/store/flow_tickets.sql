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
