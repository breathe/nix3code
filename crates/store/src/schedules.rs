//! Durable thread-scoped scheduled tasks (one-shot timers and recurring intervals).
//!
//! Schedules are operational state (surviving `Store::rebuild()`), auto-cancelled when their
//! thread is archived, deleted when their thread is deleted, and fired atomically in the same
//! SQLite transaction as their queued prompt (`Event::MessageQueued`) and wakeup accounting.

use nc_protocol::{Event, Stored};
use rusqlite::{OptionalExtension, Row, params};

use super::{Result, Store, WakeupCommit, append_event, apply_wakeup_commit, invariant};

/// One persisted scheduled task belonging to a single thread.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ScheduledTask {
    pub id: String,
    pub thread_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_request_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pinned_domain: Option<String>,
    pub fire_hop: u8,
    pub prompt: String,
    pub interval_secs: u64,
    pub recurring: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_runs: Option<u32>,
    pub runs: u32,
    pub next_fire_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_fired_at: Option<i64>,
    pub created_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cancelled_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cancel_reason: Option<String>,
}

const COLS: &str = "id, thread_id, client_request_id, pinned_domain, fire_hop, prompt, \
                    interval_secs, recurring, max_runs, runs, next_fire_at, last_fired_at, \
                    created_at, cancelled_at, cancel_reason";

fn row_to_task(r: &Row<'_>) -> rusqlite::Result<ScheduledTask> {
    Ok(ScheduledTask {
        id: r.get(0)?,
        thread_id: r.get(1)?,
        client_request_id: r.get(2)?,
        pinned_domain: r.get(3)?,
        fire_hop: r.get::<_, i64>(4)?.clamp(0, i64::from(u8::MAX)) as u8,
        prompt: r.get(5)?,
        interval_secs: r.get::<_, i64>(6)?.max(0) as u64,
        recurring: r.get::<_, i64>(7)? != 0,
        max_runs: r.get::<_, Option<i64>>(8)?.map(|v| v.max(0) as u32),
        runs: r.get::<_, i64>(9)?.max(0) as u32,
        next_fire_at: r.get(10)?,
        last_fired_at: r.get(11)?,
        created_at: r.get(12)?,
        cancelled_at: r.get(13)?,
        cancel_reason: r.get(14)?,
    })
}

impl Store {
    /// Persist a new scheduled task atomically, honoring optional `client_request_id`
    /// idempotency per thread and enforcing `max_active_per_thread`.
    /// Returns `(task, deduplicated)`.
    pub fn create_schedule(
        &mut self,
        task: &ScheduledTask,
        max_active_per_thread: usize,
    ) -> Result<(ScheduledTask, bool)> {
        let tx = self.conn.transaction()?;
        if let Some(ref req_id) = task.client_request_id {
            let existing = tx
                .query_row(
                    &format!(
                        "SELECT {COLS} FROM scheduled_tasks \
                         WHERE thread_id = ?1 AND pinned_domain IS ?2 AND client_request_id = ?3"
                    ),
                    params![task.thread_id, task.pinned_domain, req_id],
                    row_to_task,
                )
                .optional()?;
            if let Some(existing) = existing {
                if existing.prompt != task.prompt
                    || existing.interval_secs != task.interval_secs
                    || existing.recurring != task.recurring
                    || existing.max_runs != task.max_runs
                {
                    return invariant(format!(
                        "client_request_id {req_id:?} was already used for a different schedule"
                    ));
                }
                tx.commit()?;
                return Ok((existing, true));
            }
        }
        let active: i64 = tx.query_row(
            "SELECT COUNT(*) FROM scheduled_tasks WHERE thread_id = ?1 AND cancelled_at IS NULL",
            [&task.thread_id],
            |r| r.get(0),
        )?;
        if active.max(0) as usize >= max_active_per_thread {
            return invariant(format!(
                "thread {} already has {max_active_per_thread} active scheduled tasks",
                task.thread_id
            ));
        }
        tx.execute(
            "INSERT INTO scheduled_tasks \
             (id, thread_id, client_request_id, pinned_domain, fire_hop, prompt, interval_secs, \
              recurring, max_runs, runs, next_fire_at, last_fired_at, created_at, \
              cancelled_at, cancel_reason) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
            params![
                task.id,
                task.thread_id,
                task.client_request_id,
                task.pinned_domain,
                i64::from(task.fire_hop),
                task.prompt,
                task.interval_secs as i64,
                i64::from(task.recurring),
                task.max_runs.map(i64::from),
                i64::from(task.runs),
                task.next_fire_at,
                task.last_fired_at,
                task.created_at,
                task.cancelled_at,
                task.cancel_reason,
            ],
        )?;
        tx.commit()?;
        Ok((task.clone(), false))
    }

    /// Look up one scheduled task by id.
    pub fn get_schedule(&self, id: &str) -> Result<Option<ScheduledTask>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {COLS} FROM scheduled_tasks WHERE id = ?1"),
                [id],
                row_to_task,
            )
            .optional()?)
    }

    /// Return the pinned domain recorded when a scheduled task queued `message_id`.
    /// `None` means `message_id` was not queued by a schedule; `Some(domain)` means it was
    /// queued by a schedule pinned to `domain` (which itself may be `None`).
    pub fn queued_schedule_pin(&self, message_id: &str) -> Result<Option<Option<String>>> {
        Ok(self
            .conn
            .query_row(
                "SELECT pinned_domain FROM queued_schedule_pins WHERE message_id = ?1",
                [message_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?)
    }

    /// Return the pinned domain carried by an active or restart-interrupted scheduled turn.
    pub fn turn_schedule_pin(&self, turn_id: &str) -> Result<Option<Option<String>>> {
        Ok(self
            .conn
            .query_row(
                "SELECT pinned_domain FROM turn_schedule_pins WHERE turn_id = ?1",
                [turn_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?)
    }

    /// Delete any persisted scheduled-turn domain pin for `turn_id`.
    pub fn clear_turn_schedule_pin(&self, turn_id: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM turn_schedule_pins WHERE turn_id = ?1",
            [turn_id],
        )?;
        Ok(())
    }

    /// Return `true` if `turn_id` or any ancestor along its persisted `continues` chain was
    /// started by a scheduled task (`Sender::Agent { thread_id, title: "Scheduled task" }`).
    /// Used to fail closed on unpinned legacy scheduled turns and continuations after a
    /// schema 19 -> 20 upgrade (where `continues` turns intentionally have `sender = None`).
    pub fn turn_originates_from_schedule(&self, thread_id: &str, turn_id: &str) -> Result<bool> {
        let mut cur = Some(turn_id.to_owned());
        let mut seen = std::collections::HashSet::new();
        while let Some(id) = cur {
            if !seen.insert(id.clone()) {
                break;
            }
            let row: Option<(Option<String>, Option<String>)> = self
                .conn
                .query_row(
                    "SELECT continues, sender FROM turns WHERE id = ?1 AND thread_id = ?2",
                    params![id, thread_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((continues, sender_json)) = row else {
                break;
            };
            if let Some(raw) = sender_json
                && let Ok(nc_protocol::Sender::Agent {
                    thread_id: s_tid,
                    title,
                }) = serde_json::from_str::<nc_protocol::Sender>(&raw)
                && s_tid == thread_id
                && title == "Scheduled task"
            {
                return Ok(true);
            }
            cur = continues;
        }
        Ok(false)
    }

    /// List scheduled tasks, optionally filtered by `thread_id`, `pinned_domain`
    /// (`Some(d)` requires `pinned_domain IS d`; `None` returns all domains), and active-only.
    pub fn list_schedules(
        &self,
        thread_id: Option<&str>,
        pinned_domain: Option<Option<&str>>,
        include_inactive: bool,
    ) -> Result<Vec<ScheduledTask>> {
        let (filter_domain, domain_val) = match pinned_domain {
            Some(d) => (1i64, d),
            None => (0i64, None),
        };
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {COLS} FROM scheduled_tasks \
             WHERE (?1 IS NULL OR thread_id = ?1) \
               AND (?2 = 0 OR pinned_domain IS ?3) \
               AND (?4 = 1 OR cancelled_at IS NULL) \
             ORDER BY cancelled_at IS NOT NULL, next_fire_at ASC, created_at ASC, id ASC"
        ))?;
        let rows = stmt
            .query_map(
                params![
                    thread_id,
                    filter_domain,
                    domain_val,
                    i64::from(include_inactive)
                ],
                row_to_task,
            )?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Cancel an active schedule by exact id, optionally restricted to `thread_id` and
    /// `pinned_domain`. Returns `true` if an active schedule was cancelled.
    pub fn cancel_schedule(
        &self,
        id: &str,
        thread_id: Option<&str>,
        pinned_domain: Option<Option<&str>>,
        now_ms: i64,
        reason: &str,
    ) -> Result<bool> {
        let (filter_domain, domain_val) = match pinned_domain {
            Some(d) => (1i64, d),
            None => (0i64, None),
        };
        let n = self.conn.execute(
            "UPDATE scheduled_tasks \
             SET cancelled_at = ?1, cancel_reason = ?2 \
             WHERE id = ?3 AND cancelled_at IS NULL \
               AND (?4 IS NULL OR thread_id = ?4) \
               AND (?5 = 0 OR pinned_domain IS ?6)",
            params![now_ms, reason, id, thread_id, filter_domain, domain_val],
        )?;
        Ok(n > 0)
    }

    /// Active schedules whose `next_fire_at <= now_ms`, oldest due first.
    pub fn due_schedules(&self, now_ms: i64, limit: usize) -> Result<Vec<ScheduledTask>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {COLS} FROM scheduled_tasks \
             WHERE cancelled_at IS NULL AND next_fire_at <= ?1 \
             ORDER BY next_fire_at ASC, created_at ASC, id ASC \
             LIMIT ?2"
        ))?;
        let rows = stmt
            .query_map(params![now_ms, limit as i64], row_to_task)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Earliest `next_fire_at` among all active schedules, or `None` when none are active.
    pub fn next_schedule_fire_at(&self) -> Result<Option<i64>> {
        Ok(self.conn.query_row(
            "SELECT MIN(next_fire_at) FROM scheduled_tasks WHERE cancelled_at IS NULL",
            [],
            |r| r.get(0),
        )?)
    }

    /// Defer a due schedule's `next_fire_at` without firing (used when the thread's rolling
    /// wakeup budget is temporarily saturated so the scheduler does not spin).
    pub fn defer_schedule(
        &self,
        id: &str,
        expected_next_fire_at: i64,
        new_next_fire_at: i64,
    ) -> Result<bool> {
        let n = self.conn.execute(
            "UPDATE scheduled_tasks SET next_fire_at = ?1 \
             WHERE id = ?2 AND cancelled_at IS NULL AND next_fire_at = ?3",
            params![new_next_fire_at, id, expected_next_fire_at],
        )?;
        Ok(n > 0)
    }

    /// Atomically claim one due tick of schedule `id`, advance or complete it (never firing a
    /// catch-up burst after sleep/restart), append its queued prompt `event`, and apply `wakeup`
    /// accounting in a single SQLite transaction.
    pub fn fire_schedule(
        &mut self,
        id: &str,
        expected_next_fire_at: i64,
        now_ms: i64,
        event: Event,
        wakeup: &WakeupCommit,
    ) -> Result<Option<Stored>> {
        let Event::MessageQueued {
            thread_id: event_thread_id,
            message_id,
            review: false,
            ..
        } = &event
        else {
            return invariant("scheduled task firing must append a non-review MessageQueued event");
        };
        let tx = self.conn.transaction()?;
        let Some(task) = tx
            .query_row(
                &format!(
                    "SELECT {COLS} FROM scheduled_tasks \
                     WHERE id = ?1 AND cancelled_at IS NULL AND next_fire_at = ?2"
                ),
                params![id, expected_next_fire_at],
                row_to_task,
            )
            .optional()?
        else {
            return Ok(None);
        };
        if event_thread_id != &task.thread_id {
            return invariant("scheduled task firing must target the schedule's own thread");
        }
        let new_runs = task.runs.saturating_add(1);
        let finished = !task.recurring || task.max_runs.is_some_and(|m| new_runs >= m);
        let changed = if finished {
            tx.execute(
                "UPDATE scheduled_tasks \
                 SET runs = ?1, last_fired_at = ?2, cancelled_at = ?2, cancel_reason = 'completed' \
                 WHERE id = ?3 AND cancelled_at IS NULL AND next_fire_at = ?4",
                params![i64::from(new_runs), now_ms, id, expected_next_fire_at],
            )?
        } else {
            let interval_ms = (task.interval_secs as i64).saturating_mul(1000).max(1000);
            let next_fire_at = now_ms.saturating_add(interval_ms);
            tx.execute(
                "UPDATE scheduled_tasks \
                 SET runs = ?1, last_fired_at = ?2, next_fire_at = ?3 \
                 WHERE id = ?4 AND cancelled_at IS NULL AND next_fire_at = ?5",
                params![
                    i64::from(new_runs),
                    now_ms,
                    next_fire_at,
                    id,
                    expected_next_fire_at
                ],
            )?
        };
        if changed == 0 {
            return Ok(None);
        }
        let seq = append_event(&tx, now_ms, &event)?;
        apply_wakeup_commit(&tx, now_ms, wakeup)?;
        tx.execute(
            "INSERT INTO queued_schedule_pins (message_id, thread_id, pinned_domain) \
             VALUES (?1, ?2, ?3)",
            params![message_id, task.thread_id, task.pinned_domain],
        )?;
        tx.commit()?;
        Ok(Some(Stored {
            seq,
            at: now_ms,
            event,
        }))
    }
}
