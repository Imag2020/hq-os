-- Cognitive Core C2 (docs/COGNITIVE.md): per-session progress facts for stagnation detection and model benchmarks.
-- Additive only; rollback: 008_c2.down.sql (manual).
ALTER TABLE sessions ADD COLUMN results_new INTEGER;   -- new proven results in the agent's checkpoint
ALTER TABLE sessions ADD COLUMN report_only INTEGER;   -- commits touched only reports/notes
ALTER TABLE sessions ADD COLUMN plan_sig TEXT;         -- fingerprint of focus + plan at the end of the session
ALTER TABLE sessions ADD COLUMN model_name TEXT;       -- model actually loaded (llama.cpp /props), else hq.toml model
ALTER TABLE sessions ADD COLUMN seen_msg INTEGER;     -- last message id included in the brief (wake on newer ones)
ALTER TABLE sessions ADD COLUMN seen_ev INTEGER;      -- last event id included in the brief
