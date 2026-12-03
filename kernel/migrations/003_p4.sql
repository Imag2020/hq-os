-- P4: routing override per session (CoS "deep thinking"), pinned knowledge, WUI releases lookup
ALTER TABLE sessions ADD COLUMN route TEXT;
ALTER TABLE knowledge ADD COLUMN pinned INTEGER NOT NULL DEFAULT 0;
CREATE INDEX IF NOT EXISTS wui_releases_status ON wui_releases(status, id);
CREATE INDEX IF NOT EXISTS messages_to ON messages(to_agent, id);
