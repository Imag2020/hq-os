ALTER TABLE sessions ADD COLUMN progress INTEGER;
CREATE INDEX idx_events_unprocessed ON events(processed_at, id);
CREATE INDEX idx_sessions_task ON sessions(task_id, role);
CREATE INDEX idx_accept ON acceptance_runs(project_id, check_id, id);
CREATE UNIQUE INDEX idx_milestone_ord ON milestones(project_id, ord);
