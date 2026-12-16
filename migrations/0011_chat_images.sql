-- Images sent in an agent chat: they belong to the session, not to a task (task_id stays NULL).
ALTER TABLE attachments ADD COLUMN session_id TEXT REFERENCES agent_sessions(id) ON DELETE CASCADE;
CREATE INDEX attachments_session ON attachments(session_id);
