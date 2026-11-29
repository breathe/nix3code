-- Messages sent while a turn was running, waiting to become the next turn.
CREATE TABLE queued (
  id         TEXT PRIMARY KEY,
  thread_id  TEXT NOT NULL REFERENCES threads(id),
  text       TEXT NOT NULL,
  seq        INTEGER NOT NULL
);
CREATE INDEX queued_by_thread ON queued (thread_id, seq);
