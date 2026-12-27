-- Durable thread-scoped scheduled tasks (one-shot timers and recurring intervals).
-- Operational table: survives projection rebuilds, cleaned up on live ThreadDeleted,
-- and auto-cancelled on live ThreadArchived(archived=true).
CREATE TABLE scheduled_tasks (
    id                TEXT PRIMARY KEY,
    thread_id         TEXT NOT NULL,
    client_request_id TEXT,
    pinned_domain     TEXT,
    fire_hop          INTEGER NOT NULL DEFAULT 1,
    prompt            TEXT NOT NULL,
    interval_secs     INTEGER NOT NULL,
    recurring         INTEGER NOT NULL DEFAULT 0,
    max_runs          INTEGER,
    runs              INTEGER NOT NULL DEFAULT 0,
    next_fire_at      INTEGER NOT NULL,
    last_fired_at     INTEGER,
    created_at        INTEGER NOT NULL,
    cancelled_at      INTEGER,
    cancel_reason     TEXT
);
CREATE INDEX scheduled_tasks_due ON scheduled_tasks (next_fire_at) WHERE cancelled_at IS NULL;
CREATE INDEX scheduled_tasks_thread ON scheduled_tasks (thread_id, created_at);
CREATE UNIQUE INDEX scheduled_tasks_idempotency
    ON scheduled_tasks (thread_id, client_request_id)
    WHERE client_request_id IS NOT NULL;
