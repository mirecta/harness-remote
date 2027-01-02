-- Groups of users: each group has permissions per project like a user; a user gets their own plus their groups'.
CREATE TABLE user_groups (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    name       TEXT NOT NULL UNIQUE COLLATE NOCASE,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now'))
);
CREATE TABLE group_projects (
    group_id   INTEGER NOT NULL REFERENCES user_groups(id) ON DELETE CASCADE,
    project_id INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    perms      TEXT NOT NULL DEFAULT 'read',
    PRIMARY KEY (group_id, project_id)
);
CREATE TABLE group_members (
    group_id  INTEGER NOT NULL REFERENCES user_groups(id) ON DELETE CASCADE,
    viewer_id INTEGER NOT NULL REFERENCES viewers(id) ON DELETE CASCADE,
    PRIMARY KEY (group_id, viewer_id)
);
-- Second factor of each user ('' = none) and the last 30 s window used (a code works once).
ALTER TABLE viewers ADD COLUMN totp_secret TEXT NOT NULL DEFAULT '';
ALTER TABLE viewers ADD COLUMN totp_last INTEGER NOT NULL DEFAULT 0;
ALTER TABLE viewers ADD COLUMN last_login TEXT;
-- Whether this session was opened with a second factor (needed when two-factor is required for everyone).
ALTER TABLE web_sessions ADD COLUMN mfa_login INTEGER NOT NULL DEFAULT 0;
