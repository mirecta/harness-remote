-- Manual ordering of tasks (lower = higher on the board, taken first by agents).
ALTER TABLE tasks ADD COLUMN rank REAL NOT NULL DEFAULT 0;
UPDATE tasks SET rank = priority * 1000000 + id * 1000;
CREATE INDEX tasks_rank ON tasks(project_id, status, rank);
