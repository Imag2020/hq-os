-- Manual rollback of 008_c2.sql (stop the daemon, back up var/hq.db first).
BEGIN;
ALTER TABLE sessions DROP COLUMN results_new;
ALTER TABLE sessions DROP COLUMN report_only;
ALTER TABLE sessions DROP COLUMN plan_sig;
ALTER TABLE sessions DROP COLUMN model_name;
ALTER TABLE sessions DROP COLUMN seen_msg;
ALTER TABLE sessions DROP COLUMN seen_ev;
PRAGMA user_version=7;
COMMIT;
