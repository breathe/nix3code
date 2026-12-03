-- Authorization domains: a name, the directories whose threads belong to it (a JSON array),
-- and whether its agents run with the machine's own credentials. A login belongs to at most one.
CREATE TABLE domains (
  id         TEXT PRIMARY KEY,
  name       TEXT NOT NULL UNIQUE,
  roots      TEXT NOT NULL,
  ambient    INTEGER NOT NULL,
  created_at INTEGER NOT NULL
);
ALTER TABLE accounts ADD COLUMN domain_id TEXT;
