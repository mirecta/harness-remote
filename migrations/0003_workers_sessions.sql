-- Machines running `harness worker`.
CREATE TABLE workers (
    name      TEXT PRIMARY KEY,
    hostname  TEXT NOT NULL DEFAULT '',
    version   TEXT NOT NULL DEFAULT '',
    projects  TEXT NOT NULL DEFAULT '[]',   -- JSON [{slug, path, auto, exists}]
    online    INTEGER NOT NULL DEFAULT 0,
    last_seen TEXT
);

-- Claude Code sessions driven over ACP by a worker.
-- status: starting | idle | running | ended | error
CREATE TABLE agent_sessions (
    id         TEXT PRIMARY KEY,
    worker     TEXT NOT NULL,
    project_id INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    task_id    INTEGER REFERENCES tasks(id) ON DELETE SET NULL,
    title      TEXT NOT NULL DEFAULT '',
    cwd        TEXT NOT NULL DEFAULT '',
    branch     TEXT NOT NULL DEFAULT '',
    status     TEXT NOT NULL DEFAULT 'starting',
    mode       TEXT NOT NULL DEFAULT 'default',
    auto       INTEGER NOT NULL DEFAULT 0,
    error      TEXT NOT NULL DEFAULT '',
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now')),
    updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now'))
);
CREATE INDEX agent_sessions_task ON agent_sessions(task_id);

-- Transcript: every ACP update / user prompt / permission request of a session.
CREATE TABLE session_events (
    session_id TEXT NOT NULL REFERENCES agent_sessions(id) ON DELETE CASCADE,
    seq        INTEGER NOT NULL,
    data       TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now')),
    PRIMARY KEY (session_id, seq)
);
