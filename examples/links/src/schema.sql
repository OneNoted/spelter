CREATE TABLE IF NOT EXISTS links (
    slug text PRIMARY KEY,
    target text NOT NULL
);
CREATE TABLE IF NOT EXISTS clicks (
    event text PRIMARY KEY,
    slug text NOT NULL REFERENCES links (slug),
    occurred timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS clicks_by_link ON clicks (slug);
CREATE INDEX IF NOT EXISTS clicks_by_date ON clicks (occurred);

CREATE OR REPLACE FUNCTION pg_temp.configure_login(role_name text, pass text)
RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = role_name) THEN
        EXECUTE format('CREATE ROLE %I LOGIN', role_name);
    END IF;
    EXECUTE format('ALTER ROLE %I PASSWORD %L', role_name, pass);
END;
$$;
