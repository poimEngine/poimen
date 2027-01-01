INSERT OR IGNORE INTO flow_chat_grants(thread_uid,ceiling)
SELECT f.thread_uid,json_extract(CASE WHEN n.type='object' THEN n.value END,'$.ceiling')
FROM flow_chat_limits f JOIN flow_native_attempts a ON a.thread_uid=f.thread_uid
JOIN flow_tickets t ON t.attempt_uid=a.attempt_uid AND t.run_uid=f.run_uid
JOIN event_pattern_bindings b ON b.run_uid=f.run_uid
JOIN json_each(CASE WHEN json_valid(b.review_json) THEN b.review_json ELSE '{}' END) n
  ON n.key=t.node_id AND n.type='object'
WHERE NOT EXISTS(SELECT 1 FROM flow_chat_grants g WHERE g.thread_uid=f.thread_uid)
  AND json_extract(CASE WHEN n.type='object' THEN n.value END,'$.model')=f.model
  AND json_extract(CASE WHEN n.type='object' THEN n.value END,'$.ceiling') IN ('deny','ask','edit','full');
