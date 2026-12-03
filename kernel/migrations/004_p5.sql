-- P5: soft delete of projects, auto-apply flag of threads
ALTER TABLE projects ADD COLUMN deleted_at TEXT;
ALTER TABLE threads ADD COLUMN auto INTEGER NOT NULL DEFAULT 0;
ALTER TABLE threads ADD COLUMN created_at TEXT;
CREATE INDEX IF NOT EXISTS sessions_thread ON sessions(thread_id);
