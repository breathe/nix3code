-- Domain pins for queued and running scheduled turns, plus domain-scoped schedule idempotency.
-- Survives projection rebuilds; preserves original schedule authority across busy-queue waits
-- and server restarts even when a thread's project and account move together into another domain.
CREATE TABLE IF NOT EXISTS queued_schedule_pins (
    message_id    TEXT PRIMARY KEY,
    thread_id     TEXT NOT NULL,
    pinned_domain TEXT
);
CREATE INDEX IF NOT EXISTS queued_schedule_pins_thread ON queued_schedule_pins (thread_id);

CREATE TABLE IF NOT EXISTS turn_schedule_pins (
    turn_id       TEXT PRIMARY KEY,
    thread_id     TEXT NOT NULL,
    pinned_domain TEXT
);
CREATE INDEX IF NOT EXISTS turn_schedule_pins_thread ON turn_schedule_pins (thread_id);

-- Scope schedule idempotency by (thread_id, pinned_domain, client_request_id) so a reassigned
-- thread in a new domain cannot deduplicate against or probe old-domain schedules.
DROP INDEX IF EXISTS scheduled_tasks_idempotency;
CREATE UNIQUE INDEX scheduled_tasks_idempotency
    ON scheduled_tasks (
        thread_id,
        CASE WHEN pinned_domain IS NULL THEN 0 ELSE 1 END,
        IFNULL(pinned_domain, ''),
        client_request_id
    )
    WHERE client_request_id IS NOT NULL;
