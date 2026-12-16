-- Every task a session has worked on. agent_sessions.task_id is the one it works on now: an agent that
-- finishes a task and claims the next one in the same conversation moves along.
CREATE TABLE session_tasks (
    session_id TEXT NOT NULL REFERENCES agent_sessions(id) ON DELETE CASCADE,
    task_id    INTEGER NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now')),
    PRIMARY KEY (session_id, task_id)
);
CREATE INDEX session_tasks_task ON session_tasks(task_id);
INSERT INTO session_tasks (session_id, task_id, created_at) SELECT id, task_id, created_at FROM agent_sessions WHERE task_id IS NOT NULL;
