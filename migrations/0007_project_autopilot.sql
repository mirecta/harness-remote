-- Autopilot: the server keeps up to autopilot_max agents working on the project's To do tasks (in board order),
-- on online machines that have the project, without permission prompts, each in its own git worktree.
ALTER TABLE projects ADD COLUMN autopilot INTEGER NOT NULL DEFAULT 0;
ALTER TABLE projects ADD COLUMN autopilot_max INTEGER NOT NULL DEFAULT 2;
