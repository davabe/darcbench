-- Runs inside the migrate transaction with an exclusive schema-version lock.
-- Stop old workers first. The v1 result already records its validator.
-- A legacy rejection has no such evidence. Never attribute it to a new build.
ALTER TABLE runs ADD COLUMN deleting_store text;
ALTER TABLE jobs ADD COLUMN validator text;
DO $$
DECLARE t bigint;
BEGIN
    FOR t IN SELECT id FROM teams LOOP
        PERFORM set_config('darc.team', t::text, true);
        UPDATE jobs SET validator =
            CASE WHEN result IS NULL AND failure IS NULL
                 THEN current_setting('darc.migration_validator')
                 ELSE coalesce(nullif(result->>'validator_version',''), 'legacy-unknown')
            END
        WHERE team=t;
    END LOOP;
END $$;
ALTER TABLE jobs
    ALTER COLUMN validator SET NOT NULL,
    DROP CONSTRAINT jobs_pkey,
    ADD PRIMARY KEY(team,digest,model,validator);
UPDATE version SET v=2 WHERE v=1;
