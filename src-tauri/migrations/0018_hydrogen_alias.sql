-- The shared merge preserves custom labels. Normalize only the generated
-- cache-write label if the old platform row won the price merge.
UPDATE model_prices
SET display_name = 'gemini-4-hydrogen · cache-write'
WHERE pricing_id = 'gemini-4-hydrogen@cache-write'
  AND display_name = 'gemini-4-hydrogen-tiered · cache-write';
