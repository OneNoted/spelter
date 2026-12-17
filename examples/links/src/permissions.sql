REVOKE CREATE ON SCHEMA public FROM PUBLIC;
GRANT SELECT, INSERT ON links TO links_writer;
GRANT SELECT (slug) ON clicks TO links_writer;
GRANT SELECT ON links TO links_reader;
GRANT INSERT ON clicks TO links_analytics;
GRANT DELETE, SELECT (occurred) ON clicks TO links_cleanup;
