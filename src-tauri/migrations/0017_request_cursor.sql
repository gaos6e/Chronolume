-- Native Codex accounting mode and legacy counters must survive appends and restarts.
ALTER TABLE source_files ADD COLUMN codex_usage_json TEXT NOT NULL DEFAULT '{}';
-- Lifecycle segments belong to one rollout, even when edits share a session.
ALTER TABLE activity_segments ADD COLUMN source_file_id INTEGER REFERENCES source_files(id) ON DELETE CASCADE;
CREATE INDEX idx_activity_source ON activity_segments(source_file_id);
