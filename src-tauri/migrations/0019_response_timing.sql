-- Retain request totals independently of prices, activity and 90-day event detail.
-- A cross-midnight response moves only its coverage denominator to the end day.
CREATE TABLE session_daily_responses (
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    source_file_id INTEGER NOT NULL REFERENCES source_files(id) ON DELETE CASCADE,
    local_date TEXT NOT NULL,
    timezone_id TEXT NOT NULL,
    model_provider TEXT NOT NULL,
    model_raw TEXT NOT NULL,
    measured_output INTEGER NOT NULL CHECK (measured_output >= 0),
    response_ms INTEGER NOT NULL CHECK (response_ms >= 0),
    sample_count INTEGER NOT NULL CHECK (sample_count >= 0),
    estimated_count INTEGER NOT NULL CHECK (estimated_count BETWEEN 0 AND sample_count),
    output_shift INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (session_id, source_file_id, local_date, timezone_id, model_provider, model_raw)
) STRICT, WITHOUT ROWID;
CREATE INDEX idx_response_source ON session_daily_responses(source_file_id);
CREATE INDEX idx_response_date ON session_daily_responses(local_date, model_raw);

ALTER TABLE usage_events ADD COLUMN response_end_ms INTEGER;
ALTER TABLE usage_events ADD COLUMN response_ms INTEGER;
ALTER TABLE usage_events ADD COLUMN response_estimated INTEGER;
CREATE INDEX idx_usage_response_end ON usage_events(COALESCE(response_end_ms, occurred_at_ms));
ALTER TABLE source_files ADD COLUMN response_backfill INTEGER NOT NULL DEFAULT 0;
UPDATE source_files SET response_backfill = 1
WHERE parser_version = 12 AND status = 'ready' AND agent NOT IN ('claude', 'workbuddy')
  AND source_kind IN ('session','archived_session') AND source_key NOT LIKE 'recovery:%';

-- Only these five adapters changed. Do not replay unrelated sources for TPS.
UPDATE source_files SET parser_version = 13
WHERE parser_version = 12 AND (agent IN ('claude', 'workbuddy') OR source_kind IN ('state_db','logs_db'));
