-- Identify the OpenCode route before merging it with the base Flash model.
UPDATE source_files SET parser_version = 0
WHERE session_id IN (
    SELECT session_id FROM session_model_segments
    WHERE model_raw IN ('deepseek-v4.1-flash-ultra', 'deepseek-v4.1-flash-ultra-fast')
);

-- The shared alias merge predates schema 15. Save only the timing that moves
-- from alias rows. Any row already using the canonical ID keeps its own timing.
CREATE TEMP TABLE alias_timing AS
SELECT session_id, local_date, timezone_id, model_provider, archived,
       current_model_name(model_raw) AS model_id,
       current_pricing_id(pricing_model_id) AS price_id,
       SUM(timed_output_tokens) AS timed_output_tokens,
       SUM(tps_excluded_ms) AS tps_excluded_ms
FROM session_daily_usage
WHERE (timed_output_tokens IS NOT NULL OR tps_excluded_ms <> 0)
  AND (model_raw <> current_model_name(model_raw)
       OR pricing_model_id <> current_pricing_id(pricing_model_id))
GROUP BY session_id, local_date, timezone_id, model_provider, archived, model_id, price_id;
