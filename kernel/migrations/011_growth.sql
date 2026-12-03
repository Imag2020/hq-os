-- KPDB: every time a known problem (knowledge row tagged kpdb) was observed, with the session/task that shows it (growth.rs).
CREATE TABLE kpdb_hits(knowledge_id INTEGER NOT NULL, ref TEXT NOT NULL, ts TEXT NOT NULL, PRIMARY KEY(knowledge_id, ref));
