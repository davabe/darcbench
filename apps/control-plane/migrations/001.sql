-- Dedicated database. Fail rather than adopt a pre-existing schema.
BEGIN;
CREATE SCHEMA darc;
SET LOCAL search_path = darc, pg_catalog;
CREATE TABLE version (v integer PRIMARY KEY);
INSERT INTO version VALUES (1);

CREATE TABLE organisations (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    name text NOT NULL UNIQUE
);
CREATE TABLE teams (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    org bigint NOT NULL REFERENCES organisations,
    name text NOT NULL,
    UNIQUE(org,name)
);
-- A key grants exactly one role on one team. Redeeming an invitation changes
-- the role and replaces the secret, preserving the subject id in the audit log.
CREATE TABLE principals (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    team bigint NOT NULL REFERENCES teams,
    name text NOT NULL,
    kind text NOT NULL CHECK (kind IN ('owner','operator','reader','invite','agent')),
    secret_hash text NOT NULL UNIQUE,
    public_key text,
    issuer bigint,
    expires timestamptz,
    revoked boolean NOT NULL DEFAULT false,
    window_start timestamptz NOT NULL DEFAULT now(),
    requests integer NOT NULL DEFAULT 0,
    UNIQUE(team,id),
    FOREIGN KEY(team,issuer) REFERENCES principals(team,id),
    CHECK ((kind IN ('agent','invite')) = (public_key IS NOT NULL)),
    CHECK ((kind = 'invite') = (expires IS NOT NULL))
);
CREATE UNIQUE INDEX one_agent ON principals(team,public_key)
    WHERE kind = 'agent' AND NOT revoked;

CREATE TABLE uploads (
    team bigint NOT NULL,
    agent bigint NOT NULL,
    transfer text NOT NULL,
    size integer NOT NULL CHECK (size BETWEEN 1 AND 8388608),
    payload bytea NOT NULL,
    touched timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY(team,agent,transfer),
    FOREIGN KEY(team,agent) REFERENCES principals(team,id),
    CHECK (octet_length(payload) < size)
);
CREATE TABLE runs (
    seq bigint GENERATED ALWAYS AS IDENTITY UNIQUE,
    team bigint NOT NULL,
    agent bigint NOT NULL,
    run_id text NOT NULL,
    digest text NOT NULL CHECK (digest ~ '^sha256:[a-f0-9]{64}$'),
    transfer text NOT NULL,
    size integer NOT NULL,
    profile text NOT NULL,
    received timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY(team,run_id),
    UNIQUE(team,digest),
    UNIQUE(team,agent,transfer),
    FOREIGN KEY(team,agent) REFERENCES principals(team,id)
);
CREATE TABLE jobs (
    team bigint NOT NULL,
    digest text NOT NULL,
    model text NOT NULL,
    queued timestamptz NOT NULL DEFAULT now(),
    result jsonb,
    failure jsonb,
    PRIMARY KEY(team,digest,model),
    FOREIGN KEY(team,digest) REFERENCES runs(team,digest),
    CHECK (result IS NULL OR failure IS NULL)
);
CREATE INDEX pending ON jobs(team,queued) WHERE result IS NULL AND failure IS NULL;
CREATE TABLE audit (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    team bigint NOT NULL,
    actor bigint,
    event text NOT NULL,
    subject text NOT NULL,
    happened timestamptz NOT NULL DEFAULT clock_timestamp(),
    FOREIGN KEY(team,actor) REFERENCES principals(team,id)
);

-- FORCE applies the guard even to the schema owner. The program refuses
-- superuser and BYPASSRLS connections. No team selected means no visible rows.
DO $$
DECLARE t text;
BEGIN
    FOREACH t IN ARRAY ARRAY['uploads','runs','jobs','audit'] LOOP
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', t);
        EXECUTE format('ALTER TABLE %I FORCE ROW LEVEL SECURITY', t);
        EXECUTE format('CREATE POLICY tenant ON %I USING (team = nullif(current_setting(''darc.team'', true), '''')::bigint)', t);
    END LOOP;
END $$;
COMMIT;
