-- Approved version of the CEO-owned files (guard.rs). content NULL = watched by fingerprint only (.env, kernel sources…).
CREATE TABLE guarded(path TEXT PRIMARY KEY, scope TEXT NOT NULL, fp TEXT NOT NULL, content BLOB, exec INTEGER NOT NULL DEFAULT 0, ts TEXT NOT NULL);
