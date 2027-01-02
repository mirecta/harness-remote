-- Users (the former read-only viewers) get permissions per project: comma-separated, see web/users.rs.
ALTER TABLE viewer_projects ADD COLUMN perms TEXT NOT NULL DEFAULT 'read';
