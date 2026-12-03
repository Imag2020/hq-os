-- Manual rollback of 006_cognitive.sql (NOT applied automatically). Stop the daemon, back up var/hq.db, then:
--   sqlite3 var/hq.db < kernel/migrations/006_cognitive.down.sql
-- and run the previous binary. Data of mission agents (checkpoints, mission versions) is lost.
BEGIN;
DROP INDEX IF EXISTS checkpoints_agent;
DROP TABLE IF EXISTS checkpoints;
DROP TABLE IF EXISTS missions;
ALTER TABLE agents DROP COLUMN mode;
ALTER TABLE agents DROP COLUMN parent_id;
ALTER TABLE agents DROP COLUMN next_mode;
ALTER TABLE agents DROP COLUMN wake_at;
ALTER TABLE messages DROP COLUMN standing;
ALTER TABLE messages DROP COLUMN revoked_at;
ALTER TABLE sessions DROP COLUMN failure;
ALTER TABLE sessions DROP COLUMN mission_version;
PRAGMA user_version=5;
COMMIT;
