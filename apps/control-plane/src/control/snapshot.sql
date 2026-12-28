-- Only the fields consumed by snapshot.rs. Keep the same shape as the
-- offline batch view and preserve the model's category order.
WITH recent AS (
    SELECT r.seq, left(r.run_id, 36) AS run_id, j.result, j.failure, j.model, r.deleting_store
    FROM runs r LEFT JOIN jobs j
      ON (j.team,j.digest,j.model,j.validator) = (r.team,r.digest,$2,$4)
      AND r.deleting_store IS NULL
    WHERE r.team = $1
    ORDER BY r.seq DESC LIMIT 50
)
SELECT jsonb_build_object(
    'run_id', run_id,
    'status', CASE WHEN deleting_store IS NOT NULL THEN 'deleting'
                   WHEN model IS NULL THEN 'needs_validation'
                   WHEN failure IS NOT NULL THEN 'rejected'
                   WHEN result IS NULL THEN 'queued' ELSE 'processed' END,
    'error', jsonb_build_object('code', left(failure->>'code', 64)),
    'result', CASE WHEN result IS NOT NULL THEN
        jsonb_build_object(
            'run_id', run_id,
            'validator_version', left(result->>'validator_version', 64),
            'started_at', left(result->>'started_at', 64),
            'source_state', left(result->>'source_state', 32),
            'sampled_metrics', (result->>'sampled_metrics')::bigint,
            'summary_only_metrics', (result->>'summary_only_metrics')::bigint,
            -- Preserve SQL NULL for checks absent in older job records.
            'contract_checked_modules', (result->>'contract_checked_modules')::bigint,
            'unknown_contract_modules', (result->>'unknown_contract_modules')::bigint,
            'missing_comparability_records', (result->>'missing_comparability_records')::bigint,
            'changed_comparability_modules', (result->>'changed_comparability_modules')::bigint,
            'cpu_allocation_gaps', (result->>'cpu_allocation_gaps')::bigint,
            'system_inventory_gaps', (result->>'system_inventory_gaps')::bigint,
            'incomplete_modules', (result->>'incomplete_modules')::bigint,
            'unattempted_modules', (result->>'unattempted_modules')::bigint,
            'unresolved_storage_targets', (result->>'unresolved_storage_targets')::bigint,
            'undersampled_storage_tails', (result->>'undersampled_storage_tails')::bigint,
            'unresolved_storage_tails', (result->>'unresolved_storage_tails')::bigint,
            'unresolved_cache_latencies', (result->>'unresolved_cache_latencies')::bigint,
            'unresolved_network_paths', (result->>'unresolved_network_paths')::bigint,
            'empty_web_capacity_windows', (result->>'empty_web_capacity_windows')::bigint,
            'unresolved_web_latencies', (result->>'unresolved_web_latencies')::bigint
        ) || (
            SELECT jsonb_object_agg(kind, jsonb_build_object(
                'scoring_model', left(card->>'scoring_model', 64),
                'profile', left(card->>'profile', 32),
                'total', (card->>'total')::double precision,
                'uncalibrated', (card->>'uncalibrated')::boolean,
                'categories', (
                    SELECT jsonb_agg(jsonb_build_object(
                        'key', left(item->>'key', 32),
                        'score', (item->>'score')::double precision,
                        'metric_count', (item->>'metric_count')::bigint
                    ) ORDER BY ord)
                    FROM jsonb_array_elements(card->'categories') WITH ORDINALITY AS c(item, ord)
                    WHERE ord <= $3
                )
            ))
            FROM (VALUES ('original', result->'original'), ('rescored', result->'rescored'))
                AS cards(kind, card)
        )
    END
)
FROM recent
ORDER BY seq DESC
