-- Only the fields consumed by snapshot.rs. Keep the same shape as the
-- offline batch view and preserve the model's category order.
WITH recent AS (
    SELECT r.seq, left(r.run_id, 36) AS run_id, j.result, j.failure
    FROM runs r JOIN jobs j USING (team, digest)
    WHERE r.team = $1 AND j.model = $2
    ORDER BY r.seq DESC LIMIT 50
)
SELECT jsonb_build_object(
    'run_id', run_id,
    'status', CASE WHEN failure IS NOT NULL THEN 'rejected'
                   WHEN result IS NULL THEN 'queued' ELSE 'processed' END,
    'error', jsonb_build_object('code', left(failure->>'code', 64)),
    'result', CASE WHEN result IS NOT NULL THEN
        jsonb_build_object(
            'run_id', run_id,
            'started_at', left(result->>'started_at', 64),
            'source_state', left(result->>'source_state', 32),
            'sampled_metrics', (result->>'sampled_metrics')::bigint,
            'summary_only_metrics', (result->>'summary_only_metrics')::bigint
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
