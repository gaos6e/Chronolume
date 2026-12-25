-- Identify the OpenCode route before merging it with the base Flash model.
UPDATE source_files SET parser_version = 0
WHERE session_id IN (
    SELECT session_id FROM session_model_segments
    WHERE model_raw IN ('deepseek-v4.1-flash-ultra', 'deepseek-v4.1-flash-ultra-fast')
);
