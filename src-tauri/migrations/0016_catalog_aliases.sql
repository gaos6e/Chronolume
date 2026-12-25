-- Revisit only sessions that may need a newly priced request bracket. A
-- segment total can rule a bracket out, but cannot select the bracket.
UPDATE source_files SET parser_version = 0
WHERE session_id IN (
    SELECT session_id FROM session_model_segments
    WHERE ((model_raw IN ('gpt-6.3-astra', 'gpt-5.4-pro', 'gpt-6-cyber')
            OR model_raw GLOB 'gpt-6.3-astra-[0-9]*'
            OR model_raw GLOB 'gpt-5.4-pro-[0-9]*'
            OR model_raw GLOB 'gpt-6-cyber-[0-9]*') AND input_tokens > 272000)
       OR (model_raw = 'muse-ember-1.0' AND input_tokens > 200000)
       OR ((model_raw = 'qwen3.6-flash' OR model_raw GLOB 'qwen3.6-flash-[0-9]*')
           AND input_tokens > 256000)
       OR ((model_raw IN ('qwen3.7-flash', 'qwen3-coder-flash')
            OR model_raw GLOB 'qwen3.7-flash-[0-9]*'
            OR model_raw GLOB 'qwen3-coder-flash-[0-9]*') AND input_tokens > 32000)
);
