UPDATE session_daily_usage AS d
SET timed_output_tokens = CASE WHEN t.timed_output_tokens IS NULL THEN d.timed_output_tokens
                               ELSE COALESCE(d.timed_output_tokens, 0) + t.timed_output_tokens END,
    tps_excluded_ms = d.tps_excluded_ms + t.tps_excluded_ms
FROM alias_timing AS t
WHERE (d.session_id, d.local_date, d.timezone_id, d.model_provider, d.archived, d.model_raw, d.pricing_model_id)
    = (t.session_id, t.local_date, t.timezone_id, t.model_provider, t.archived, t.model_id, t.price_id);
DROP TABLE alias_timing;
