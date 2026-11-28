-- The log. Everything else is a projection of it, rebuilt by replaying it.
CREATE TABLE events (
  seq       INTEGER PRIMARY KEY AUTOINCREMENT,
  at        INTEGER NOT NULL,          -- unix ms
  thread_id TEXT,                      -- null for server-wide events
  type      TEXT NOT NULL,
  data      TEXT NOT NULL              -- the event as JSON
);
CREATE INDEX events_by_thread ON events (thread_id, seq);

CREATE TABLE projects (
  id         TEXT PRIMARY KEY,
  path       TEXT NOT NULL UNIQUE,
  name       TEXT NOT NULL,
  created_at INTEGER NOT NULL
);

CREATE TABLE accounts (
  id         TEXT PRIMARY KEY,
  provider   TEXT NOT NULL,
  label      TEXT NOT NULL,
  config_dir TEXT NOT NULL UNIQUE,
  created_at INTEGER NOT NULL
);

CREATE TABLE threads (
  id                  TEXT PRIMARY KEY,
  project_id          TEXT NOT NULL REFERENCES projects (id),
  account_id          TEXT NOT NULL REFERENCES accounts (id),
  title               TEXT NOT NULL,
  model               TEXT NOT NULL,
  provider_session_id TEXT NOT NULL,
  status              TEXT NOT NULL,   -- idle | running | waiting
  active_turn_id      TEXT,
  last_seq            INTEGER NOT NULL,
  created_at          INTEGER NOT NULL,
  updated_at          INTEGER NOT NULL
);
CREATE INDEX threads_by_update ON threads (updated_at DESC);

CREATE TABLE turns (
  id         TEXT PRIMARY KEY,
  thread_id  TEXT NOT NULL REFERENCES threads (id),
  ordinal    INTEGER NOT NULL,
  status     TEXT NOT NULL,            -- running | completed | interrupted | failed
  continues  TEXT,                     -- the turn a restart cut short, for continuations
  cause      TEXT,
  error      TEXT,
  cost_usd   REAL,
  started_at INTEGER NOT NULL,
  ended_at   INTEGER,
  UNIQUE (thread_id, ordinal)
);

CREATE TABLE items (
  id        TEXT PRIMARY KEY,
  thread_id TEXT NOT NULL REFERENCES threads (id),
  turn_id   TEXT NOT NULL REFERENCES turns (id),
  ordinal   INTEGER NOT NULL,
  kind      TEXT NOT NULL,             -- user_text | assistant_text | thinking | tool_call
  status    TEXT NOT NULL,             -- streaming | done | aborted
  text      TEXT NOT NULL,
  tool      TEXT,                      -- ToolCall as JSON
  result    TEXT,                      -- tool result content as JSON
  is_error  INTEGER NOT NULL DEFAULT 0,
  UNIQUE (thread_id, ordinal)
);

CREATE TABLE requests (
  id          TEXT PRIMARY KEY,
  thread_id   TEXT NOT NULL REFERENCES threads (id),
  turn_id     TEXT NOT NULL REFERENCES turns (id),
  item_id     TEXT,
  tool_name   TEXT NOT NULL,
  input       TEXT NOT NULL,
  description TEXT,
  status      TEXT NOT NULL            -- pending | allowed | denied | expired
);
CREATE INDEX requests_by_thread ON requests (thread_id, status);
