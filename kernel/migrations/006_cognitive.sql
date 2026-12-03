-- Cognitive Core (docs/COGNITIVE.md): persistent mission agents, checkpoints, mission versions,
-- standing directives, failure classes. Additive only; rollback: 006_cognitive.down.sql (manual).
ALTER TABLE agents ADD COLUMN mode TEXT NOT NULL DEFAULT 'task';      -- task | mission
ALTER TABLE agents ADD COLUMN parent_id TEXT;                         -- delegating agent (C1)
ALTER TABLE agents ADD COLUMN next_mode TEXT;                         -- continue | wait | done (last core handoff)
ALTER TABLE agents ADD COLUMN wake_at TEXT;                           -- no core session before (backoff, wait timer)
CREATE TABLE checkpoints(
  id INTEGER PRIMARY KEY, agent_id TEXT NOT NULL, session_id TEXT, ts TEXT NOT NULL,
  json TEXT NOT NULL, tokens INTEGER, final INTEGER NOT NULL DEFAULT 0);
CREATE INDEX checkpoints_agent ON checkpoints(agent_id, id);
CREATE TABLE missions(
  project_id TEXT NOT NULL, version INTEGER NOT NULL, text TEXT NOT NULL, ts TEXT NOT NULL,
  PRIMARY KEY(project_id, version));
ALTER TABLE messages ADD COLUMN standing INTEGER NOT NULL DEFAULT 0;  -- CEO directive shown in every brief until revoked
ALTER TABLE messages ADD COLUMN revoked_at TEXT;
ALTER TABLE sessions ADD COLUMN failure TEXT;                         -- failure class (cognitive::classify)
ALTER TABLE sessions ADD COLUMN mission_version INTEGER;
