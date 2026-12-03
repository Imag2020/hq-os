-- Cognitive Core C1 (docs/COGNITIVE.md): agent-owned async jobs and services, delegation limits, shared capabilities.
-- Additive only; rollback: 007_c1.down.sql (manual).
ALTER TABLE agents ADD COLUMN max_sessions INTEGER;            -- per-agent daily cap (sub-agents: ≤ parent's)
ALTER TABLE agents ADD COLUMN temporary INTEGER NOT NULL DEFAULT 0;
CREATE TABLE jobs(
  id INTEGER PRIMARY KEY, project_id TEXT NOT NULL, agent_id TEXT, name TEXT NOT NULL, cmd TEXT NOT NULL,
  kind TEXT NOT NULL CHECK(kind IN('job','service')),
  status TEXT NOT NULL CHECK(status IN('running','done','failed','killed','lost','stopped')),
  pid INTEGER, started_at TEXT NOT NULL, ended_at TEXT, exit_code INTEGER, timeout_min INTEGER,
  restarts INTEGER NOT NULL DEFAULT 0, log TEXT, tail TEXT, session_id TEXT);
CREATE INDEX jobs_status ON jobs(status);
CREATE TABLE capabilities(
  id INTEGER PRIMARY KEY, name TEXT NOT NULL, version INTEGER NOT NULL, project_id TEXT, agent_id TEXT, session_id TEXT,
  path TEXT NOT NULL, summary TEXT NOT NULL, usage TEXT NOT NULL,
  status TEXT NOT NULL CHECK(status IN('draft','validated','deprecated')), created_at TEXT NOT NULL,
  UNIQUE(name, version));
