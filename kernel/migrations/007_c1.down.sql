-- Manual rollback of 007_c1.sql (stop the daemon, back up var/hq.db first). Running jobs must be stopped before.
BEGIN;
DROP TABLE IF EXISTS jobs;
DROP TABLE IF EXISTS capabilities;
ALTER TABLE agents DROP COLUMN max_sessions;
ALTER TABLE agents DROP COLUMN temporary;
PRAGMA user_version=6;
COMMIT;
