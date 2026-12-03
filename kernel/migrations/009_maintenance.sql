-- Database maintenance (docs/PHASE-12.md): indexes for the queries that scanned the whole history, daily cost roll-up of the
-- archived ledger. Additive only; rollback: 009_maintenance.down.sql (manual).
CREATE INDEX events_type ON events(type, ts);
CREATE INDEX events_agent ON events(agent_id, type);
CREATE INDEX accept_ts ON acceptance_runs(project_id, ts);
CREATE INDEX sessions_agent ON sessions(agent_id, ended_at);
CREATE INDEX handoffs_at ON handoffs(accepted_at);
CREATE TABLE ledger_daily(day TEXT NOT NULL, project_id TEXT, agent_id TEXT, model TEXT, sessions INTEGER, calls INTEGER,
  tokens_in INTEGER, tokens_cached INTEGER, tokens_out INTEGER, cost_usd REAL);
CREATE INDEX ledger_daily_day ON ledger_daily(day);
-- Costs over any period: recent calls + daily totals of the archived ones.
CREATE VIEW ledger_all AS
  SELECT ts, session_id, project_id, agent_id, model, 0 AS sessions, 1 AS calls, tokens_in, tokens_cached, tokens_out, cost_usd FROM budget_ledger
  UNION ALL
  SELECT day||'T00:00:00Z', NULL, project_id, agent_id, model, sessions, calls, tokens_in, tokens_cached, tokens_out, cost_usd FROM ledger_daily;
