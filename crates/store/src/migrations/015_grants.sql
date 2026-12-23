-- Revocable, time- and resource-scoped high-authority capability grants.
-- Checked live on every server call (never stored in repo-committed or agent-writable files).
CREATE TABLE capability_grants (
  id          TEXT PRIMARY KEY,
  thread_id   TEXT NOT NULL,
  domain_id   TEXT,
  project_id  TEXT NOT NULL,
  operation   TEXT NOT NULL,
  target      TEXT,
  max_uses    INTEGER,
  uses        INTEGER NOT NULL DEFAULT 0,
  expires_at  INTEGER NOT NULL,
  revoked_at  INTEGER,
  created_at  INTEGER NOT NULL
);

CREATE INDEX capability_grants_lookup
  ON capability_grants (thread_id, project_id, operation, expires_at);
