-- People who may only read tasks and their attachments, each in chosen projects.
CREATE TABLE viewers (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    name          TEXT NOT NULL UNIQUE COLLATE NOCASE,
    password_hash TEXT NOT NULL,
    created_at    TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now'))
);
CREATE TABLE viewer_projects (
    viewer_id  INTEGER NOT NULL REFERENCES viewers(id) ON DELETE CASCADE,
    project_id INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    PRIMARY KEY (viewer_id, project_id)
);
-- NULL = the owner.
ALTER TABLE web_sessions ADD COLUMN viewer_id INTEGER REFERENCES viewers(id) ON DELETE CASCADE;
