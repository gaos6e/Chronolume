-- A request may move to a different bracket after a catalog update. Only
-- replace a model/day if all of its usage buckets are still available. Dates
-- spanning the retention cutoff and older summaries keep their stored bracket.
CREATE TEMP TABLE retained_days AS
WITH detail AS (
    SELECT session_id, local_date, timezone_id, model_provider, model_raw,
           SUM(input_tokens) AS inputs, SUM(output_tokens) AS outputs,
           SUM(cached_input_tokens) AS cached, SUM(cache_write_tokens) AS writes,
           SUM(cache_write_1h_tokens) AS long_writes, SUM(reasoning_tokens) AS reasoning
    FROM usage_events GROUP BY 1, 2, 3, 4, 5
)
SELECT d.session_id, d.local_date, d.timezone_id, d.model_provider, d.model_raw,
       MIN(d.day_start_utc_ms) AS day_start, MAX(d.day_end_utc_ms) AS day_end,
       d.workspace_id, d.archived, SUM(d.active_ms) AS active_ms,
       SUM(d.tps_excluded_ms) AS excluded_ms, MAX(d.last_activity_at_ms) AS last_time
FROM session_daily_usage d JOIN detail e
    USING (session_id, local_date, timezone_id, model_provider, model_raw)
GROUP BY 1, 2, 3, 4, 5
HAVING MIN(d.archived)=MAX(d.archived) AND MIN(d.workspace_id)=MAX(d.workspace_id)
    AND SUM(d.input_tokens)=e.inputs AND SUM(d.output_tokens)=e.outputs
    AND SUM(d.cached_input_tokens)=e.cached AND SUM(d.cache_write_tokens)=e.writes
    AND SUM(d.cache_write_1h_tokens)=e.long_writes AND SUM(d.reasoning_tokens)=e.reasoning;
CREATE UNIQUE INDEX retained_days_idx ON retained_days
    (session_id, local_date, timezone_id, model_provider, model_raw);

DELETE FROM session_daily_usage
WHERE (session_id, local_date, timezone_id, model_provider, model_raw) IN
    (SELECT session_id, local_date, timezone_id, model_provider, model_raw FROM retained_days);

-- Keep activity once per model/day, even when the day has multiple brackets.
INSERT INTO session_daily_usage (
    session_id, local_date, timezone_id, day_start_utc_ms, day_end_utc_ms, workspace_id,
    model_provider, model_raw, pricing_model_id, archived, active_ms, input_tokens,
    fresh_input_tokens, cached_input_tokens, output_tokens, reasoning_tokens, total_tokens,
    priced_cost_microusd, priced_event_count, unpriced_event_count, last_activity_at_ms,
    cache_write_tokens, cache_write_1h_tokens, reported_cost_microusd, timed_output_tokens,
    tps_excluded_ms
)
SELECT d.session_id, d.local_date, d.timezone_id, d.day_start, d.day_end, d.workspace_id,
       d.model_provider, d.model_raw, COALESCE(e.pricing_model_id,''), d.archived,
       CASE WHEN ROW_NUMBER() OVER brackets = 1 THEN d.active_ms ELSE 0 END,
       SUM(e.input_tokens), SUM(e.fresh_input_tokens), SUM(e.cached_input_tokens),
       SUM(e.output_tokens), SUM(e.reasoning_tokens), SUM(e.total_tokens),
       COALESCE(SUM(e.estimated_cost_microusd),0), COUNT(e.estimated_cost_microusd),
       COUNT(*) - COUNT(e.estimated_cost_microusd), d.last_time,
       SUM(e.cache_write_tokens), SUM(e.cache_write_1h_tokens), SUM(e.reported_cost_microusd),
       SUM(e.timed_output_tokens),
       CASE WHEN ROW_NUMBER() OVER brackets = 1 THEN d.excluded_ms ELSE 0 END
FROM usage_events e JOIN retained_days d
    USING (session_id, local_date, timezone_id, model_provider, model_raw)
GROUP BY d.session_id, d.local_date, d.timezone_id, d.model_provider, d.model_raw, e.pricing_model_id
WINDOW brackets AS (PARTITION BY d.session_id, d.local_date, d.timezone_id,
                    d.model_provider, d.model_raw ORDER BY e.pricing_model_id);

DROP TABLE retained_days;
