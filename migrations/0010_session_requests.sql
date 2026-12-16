-- Permission requests and forms of agents that nobody has answered yet.
CREATE TABLE session_requests (
    request_id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL REFERENCES agent_sessions(id) ON DELETE CASCADE,
    data       TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now'))
);
CREATE INDEX idx_session_requests ON session_requests(session_id);
-- Those waiting right now.
INSERT OR IGNORE INTO session_requests (request_id, session_id, data, created_at)
SELECT json_extract(e.data, '$.request_id'), e.session_id, e.data, e.created_at
FROM session_events e JOIN agent_sessions s ON s.id = e.session_id
WHERE s.status = 'running' AND json_extract(e.data, '$.kind') IN ('permission', 'elicitation') AND json_extract(e.data, '$.request_id') IS NOT NULL
  AND NOT EXISTS (SELECT 1 FROM session_events r WHERE r.session_id = e.session_id AND r.seq > e.seq
                  AND (json_extract(r.data, '$.kind') = 'turn_end'
                       OR json_extract(r.data, '$.kind') IN ('permission_resolved', 'elicitation_resolved') AND json_extract(r.data, '$.request_id') = json_extract(e.data, '$.request_id')));
