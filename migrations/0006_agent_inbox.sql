-- Messages for agents that must not interrupt them: delivered at the agent's next tool call
-- (Claude Code hook for sessions a worker runs, harnessr MCP replies for everyone else).
-- Target: a live agent session (session_id) or whoever works on a task (task_id only).
CREATE TABLE inbox (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id   TEXT REFERENCES agent_sessions(id) ON DELETE CASCADE,
    task_id      INTEGER REFERENCES tasks(id) ON DELETE CASCADE,
    author       TEXT NOT NULL,
    body         TEXT NOT NULL,
    created_at   TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now')),
    delivered_at TEXT,
    delivered_via TEXT NOT NULL DEFAULT ''
);
CREATE INDEX inbox_pending ON inbox(delivered_at, task_id);

-- 'agent' or 'dispatcher' (a session that starts and steers other agents and is told about project events).
ALTER TABLE agent_sessions ADD COLUMN role TEXT NOT NULL DEFAULT 'agent';
-- Who started the session: 'human' or the dispatcher session id / agent name.
ALTER TABLE agent_sessions ADD COLUMN started_by TEXT NOT NULL DEFAULT 'human';

-- Last project event an agent has been told about (MCP `updates`, dispatcher sessions).
CREATE TABLE event_cursors (
    agent      TEXT NOT NULL,
    project_id INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    last_id    INTEGER NOT NULL,
    PRIMARY KEY (agent, project_id)
);
