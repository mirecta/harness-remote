-- Never reuse attachment ids: a deleted image's id (and URL /files/<id>) must not point to a new file,
-- otherwise browsers show the old image from their cache.
CREATE TABLE attachments_new (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id    INTEGER REFERENCES tasks(id) ON DELETE CASCADE,
    event_id   INTEGER REFERENCES events(id) ON DELETE SET NULL,
    filename   TEXT NOT NULL,
    mime       TEXT NOT NULL,
    size       INTEGER NOT NULL,
    path       TEXT NOT NULL,
    caption    TEXT NOT NULL DEFAULT '',
    author     TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now'))
);
INSERT INTO attachments_new SELECT id, task_id, event_id, filename, mime, size, path, caption, author, created_at FROM attachments;
DROP TABLE attachments;
ALTER TABLE attachments_new RENAME TO attachments;
CREATE INDEX attachments_task ON attachments(task_id);
-- Continue after the highest id ever used, including already deleted ones.
INSERT INTO sqlite_sequence (name, seq) SELECT 'attachments', 0 WHERE NOT EXISTS (SELECT 1 FROM sqlite_sequence WHERE name = 'attachments');
UPDATE sqlite_sequence SET seq = max(
    seq,
    coalesce((SELECT max(id) FROM attachments), 0),
    coalesce((SELECT max(CAST(json_extract(data, '$.deleted_attachment') AS INTEGER)) FROM events WHERE json_valid(data)), 0))
WHERE name = 'attachments';
