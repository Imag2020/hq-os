CREATE TABLE projects(
  id TEXT PRIMARY KEY, name TEXT NOT NULL, template TEXT, priority INTEGER NOT NULL DEFAULT 3,
  status TEXT NOT NULL CHECK(status IN('active','paused','archived')), created_at TEXT NOT NULL);

CREATE TABLE agents(
  id TEXT PRIMARY KEY, project_id TEXT NOT NULL REFERENCES projects(id),
  name TEXT NOT NULL, runtime TEXT NOT NULL DEFAULT 'pi',
  status TEXT NOT NULL CHECK(status IN('active','paused','stopped')),
  pause_reason TEXT, created_at TEXT NOT NULL);

CREATE TABLE milestones(
  id INTEGER PRIMARY KEY, project_id TEXT NOT NULL, ord INTEGER NOT NULL,
  title TEXT NOT NULL, goal TEXT NOT NULL, exit_checks TEXT NOT NULL,
  status TEXT NOT NULL CHECK(status IN('planned','active','done','dropped')),
  activated_at TEXT, done_at TEXT);

CREATE TABLE tasks(
  id INTEGER PRIMARY KEY, project_id TEXT NOT NULL, agent_id TEXT, milestone_id INTEGER,
  title TEXT NOT NULL, goal TEXT NOT NULL, dod TEXT NOT NULL, refs TEXT,
  priority INTEGER NOT NULL DEFAULT 3,
  status TEXT NOT NULL CHECK(status IN('draft','ready','running','review','done','rejected','blocked','cancelled')),
  attempts INTEGER NOT NULL DEFAULT 0, max_attempts INTEGER NOT NULL DEFAULT 3,
  review_note TEXT, created_by TEXT NOT NULL, created_at TEXT, updated_at TEXT);

CREATE TABLE sessions(
  id TEXT PRIMARY KEY, project_id TEXT, agent_id TEXT, role TEXT NOT NULL,
  task_id INTEGER, thread_id INTEGER, model TEXT, runtime TEXT,
  status TEXT NOT NULL CHECK(status IN('queued','running','ok','interrupted','killed','error')),
  trigger_event_id INTEGER, priority_score REAL,
  queued_at TEXT, started_at TEXT, ended_at TEXT,
  tokens_in INTEGER DEFAULT 0, tokens_out INTEGER DEFAULT 0, cost_usd REAL DEFAULT 0,
  max_ctx_seen INTEGER DEFAULT 0, brief_tokens INTEGER, brief_blocks TEXT,
  exit_reason TEXT, dir TEXT);

CREATE TABLE handoffs(session_id TEXT PRIMARY KEY, json TEXT NOT NULL, tokens INTEGER, accepted_at TEXT);

CREATE TABLE events(
  id INTEGER PRIMARY KEY, ts TEXT NOT NULL, type TEXT NOT NULL,
  project_id TEXT, agent_id TEXT, task_id INTEGER, payload TEXT, processed_at TEXT);

CREATE TABLE state(
  project_id TEXT NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL,
  updated_by TEXT, updated_at TEXT, PRIMARY KEY(project_id, key));

CREATE TABLE knowledge(
  id INTEGER PRIMARY KEY,
  scope TEXT NOT NULL CHECK(scope IN('global','project','agent')),
  project_id TEXT, agent_id TEXT,
  kind TEXT NOT NULL CHECK(kind IN('fact','lesson','error','skill','expertise','decision','idea')),
  title TEXT NOT NULL, body TEXT NOT NULL, tags TEXT,
  status TEXT NOT NULL CHECK(status IN('draft','verified','promoted','archived')),
  confidence REAL NOT NULL DEFAULT 0.5,
  uses INTEGER DEFAULT 0, helpful INTEGER DEFAULT 0, unhelpful INTEGER DEFAULT 0,
  last_used_at TEXT, source_session TEXT, evidence TEXT, supersedes INTEGER,
  created_at TEXT, updated_at TEXT);
CREATE VIRTUAL TABLE knowledge_fts USING fts5(title, body, tags, content='knowledge', content_rowid='id');
CREATE TRIGGER knowledge_ai AFTER INSERT ON knowledge BEGIN
  INSERT INTO knowledge_fts(rowid,title,body,tags) VALUES(new.id,new.title,new.body,new.tags); END;
CREATE TRIGGER knowledge_ad AFTER DELETE ON knowledge BEGIN
  INSERT INTO knowledge_fts(knowledge_fts,rowid,title,body,tags) VALUES('delete',old.id,old.title,old.body,old.tags); END;
CREATE TRIGGER knowledge_au AFTER UPDATE OF title,body,tags ON knowledge BEGIN
  INSERT INTO knowledge_fts(knowledge_fts,rowid,title,body,tags) VALUES('delete',old.id,old.title,old.body,old.tags);
  INSERT INTO knowledge_fts(rowid,title,body,tags) VALUES(new.id,new.title,new.body,new.tags); END;

CREATE TABLE library_docs(
  id INTEGER PRIMARY KEY, collection TEXT NOT NULL, title TEXT, authors TEXT, year INTEGER,
  url TEXT, arxiv_id TEXT, path TEXT, summary TEXT, tags TEXT, added_at TEXT);
CREATE TABLE library_chunks(id INTEGER PRIMARY KEY, doc_id INTEGER NOT NULL, ord INTEGER, text TEXT NOT NULL);
CREATE VIRTUAL TABLE library_fts USING fts5(text, content='library_chunks', content_rowid='id');
CREATE TRIGGER library_ai AFTER INSERT ON library_chunks BEGIN
  INSERT INTO library_fts(rowid,text) VALUES(new.id,new.text); END;
CREATE TRIGGER library_ad AFTER DELETE ON library_chunks BEGIN
  INSERT INTO library_fts(library_fts,rowid,text) VALUES('delete',old.id,old.text); END;

CREATE TABLE messages(
  id INTEGER PRIMARY KEY, ts TEXT NOT NULL,
  from_kind TEXT NOT NULL CHECK(from_kind IN('ceo','cos','agent','kernel')), from_id TEXT,
  to_project TEXT, to_agent TEXT,
  kind TEXT NOT NULL CHECK(kind IN('directive','message','info')),
  body TEXT NOT NULL, binding INTEGER NOT NULL DEFAULT 0,
  acked_by_session TEXT, acked_at TEXT, expires_at TEXT);

CREATE TABLE decisions(
  id INTEGER PRIMARY KEY, project_id TEXT, asked_by TEXT, kind TEXT,
  question TEXT NOT NULL, options TEXT NOT NULL, recommendation TEXT, default_option TEXT,
  payload TEXT, deadline TEXT,
  status TEXT NOT NULL CHECK(status IN('pending','answered','defaulted','cancelled')),
  answer TEXT, answered_at TEXT);

CREATE TABLE threads(
  id INTEGER PRIMARY KEY, project_id TEXT, question TEXT NOT NULL, participants TEXT NOT NULL,
  deadline TEXT, status TEXT CHECK(status IN('open','synthesizing','closed')), synthesis TEXT, created_by TEXT);
CREATE TABLE thread_posts(id INTEGER PRIMARY KEY, thread_id INTEGER, agent_id TEXT, session_id TEXT, body TEXT, ts TEXT);

CREATE TABLE budget_ledger(
  id INTEGER PRIMARY KEY, ts TEXT, session_id TEXT, project_id TEXT, agent_id TEXT,
  model TEXT, tokens_in INTEGER, tokens_cached INTEGER, tokens_out INTEGER, cost_usd REAL);

CREATE TABLE acceptance_runs(id INTEGER PRIMARY KEY, ts TEXT, project_id TEXT, check_id TEXT, passed INTEGER, output_tail TEXT);
CREATE TABLE digests(project_id TEXT, kind TEXT CHECK(kind IN('exec','state')), body TEXT, session_id TEXT, ts TEXT);
CREATE TABLE wui_releases(id INTEGER PRIMARY KEY, git_sha TEXT, color TEXT, status TEXT, ts TEXT, note TEXT);
CREATE TABLE audit(id INTEGER PRIMARY KEY, ts TEXT, actor TEXT, action TEXT, detail TEXT);

CREATE INDEX idx_tasks_proj ON tasks(project_id, status);
CREATE INDEX idx_sessions_status ON sessions(status, queued_at);
CREATE INDEX idx_ledger_ts ON budget_ledger(ts, project_id);
CREATE INDEX idx_events_ts ON events(ts);
