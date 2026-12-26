-- Durable agent wakeup hop depth, per-queued-message hop depth, rolling wakeup
-- budget timestamps, and parent-cancelled turn suppression. Operational tables
-- survive projection rebuilds.
CREATE TABLE thread_wakeup_state (
    thread_id TEXT PRIMARY KEY,
    hop       INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE queued_wakeup_hops (
    message_id TEXT PRIMARY KEY,
    thread_id  TEXT NOT NULL,
    hop        INTEGER NOT NULL
);
CREATE INDEX queued_wakeup_hops_thread ON queued_wakeup_hops (thread_id);
CREATE TABLE wakeup_events (
    id        INTEGER PRIMARY KEY AUTOINCREMENT,
    thread_id TEXT NOT NULL,
    at_ms     INTEGER NOT NULL
);
CREATE INDEX wakeup_events_thread_at ON wakeup_events (thread_id, at_ms);
CREATE TABLE suppressed_turn_wakeups (
    turn_id   TEXT PRIMARY KEY,
    thread_id TEXT NOT NULL
);
CREATE INDEX suppressed_turn_wakeups_thread ON suppressed_turn_wakeups (thread_id);
