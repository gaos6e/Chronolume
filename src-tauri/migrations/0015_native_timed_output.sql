-- Keep output with native timing separate from total billed usage.
ALTER TABLE usage_events ADD COLUMN timed_output_tokens INTEGER;
ALTER TABLE sessions ADD COLUMN timed_output_tokens INTEGER;
ALTER TABLE session_daily_usage ADD COLUMN timed_output_tokens INTEGER;
ALTER TABLE activity_segments ADD COLUMN exclude_from_tps INTEGER NOT NULL DEFAULT 0;
ALTER TABLE sessions ADD COLUMN tps_excluded_ms INTEGER NOT NULL DEFAULT 0;
ALTER TABLE session_daily_usage ADD COLUMN tps_excluded_ms INTEGER NOT NULL DEFAULT 0;
