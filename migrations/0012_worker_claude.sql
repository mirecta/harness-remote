-- Claude Code on the worker: {version, models: [{id, name, description}], auto_update, checked}.
ALTER TABLE workers ADD COLUMN claude TEXT NOT NULL DEFAULT '{}';
