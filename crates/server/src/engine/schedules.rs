//! Durable thread-scoped scheduled tasks (one-shot timers and recurring intervals).
//!
//! Schedules live in SQLite (`scheduled_tasks`), survive server restarts without firing catch-up
//! bursts, auto-cancel on thread archival, deletion, or authorization domain change, and obey the
//! same rolling wakeup budget and hop caps as peer/child agent wakeups.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use nc_protocol::{Event, Sender};
use nc_store::{ScheduledTask, WakeupCommit};

use super::agent_tools::{
    MAX_WAKEUP_HOPS, MAX_WAKEUPS_PER_WINDOW, WAKEUP_WINDOW_MS, thread_domain_id,
};
use super::{Engine, Error, Push, Result, new_id, now_ms};

/// Minimum delay for a one-shot timer (seconds).
pub(crate) const MIN_ONESHOT_DELAY_SECS: u64 = 1;
/// Minimum interval for a recurring schedule (seconds).
pub(crate) const MIN_RECURRING_INTERVAL_SECS: u64 = 10;
/// Maximum delay or interval (30 days in seconds).
pub(crate) const MAX_INTERVAL_SECS: u64 = 30 * 24 * 3600;
/// Maximum prompt payload size (bytes).
pub(crate) const MAX_PROMPT_BYTES: usize = 8 * 1024;
/// Maximum active schedules per thread.
pub(crate) const MAX_ACTIVE_PER_THREAD: usize = 16;
/// Maximum explicit `max_runs` on a recurring schedule.
pub(crate) const MAX_RECURRING_RUNS: u32 = 1000;
/// Deferral backoff when a thread's rolling wakeup budget is temporarily saturated.
const BUDGET_DEFER_MS: i64 = 30_000;

/// Parameters for creating a thread-scoped scheduled task via MCP.
#[derive(Debug, Clone)]
pub struct CreateScheduleRequest<'a> {
    pub prompt: &'a str,
    pub interval_secs: u64,
    pub recurring: bool,
    pub max_runs: Option<u32>,
    pub client_request_id: Option<&'a str>,
}

impl Engine {
    /// Create a durable one-shot or recurring schedule for `caller_thread_id`.
    /// Validates the grant's pinned domain, thread active state, hop cap, bounds, and
    /// active-schedule limit atomically under the store lock.
    pub fn create_schedule_for_agent(
        &self,
        caller_thread_id: &str,
        expected_domain: Option<&str>,
        req: CreateScheduleRequest<'_>,
    ) -> Result<(ScheduledTask, bool)> {
        let prompt = req.prompt.trim();
        if prompt.is_empty() {
            return Err(Error::Invalid(
                "schedule_task requires a non-empty prompt".into(),
            ));
        }
        if prompt.len() > MAX_PROMPT_BYTES {
            return Err(Error::Invalid(format!(
                "schedule prompt exceeds {MAX_PROMPT_BYTES} bytes"
            )));
        }
        let min_secs = if req.recurring {
            MIN_RECURRING_INTERVAL_SECS
        } else {
            MIN_ONESHOT_DELAY_SECS
        };
        if req.interval_secs < min_secs || req.interval_secs > MAX_INTERVAL_SECS {
            return Err(Error::Invalid(format!(
                "schedule {} must be between {min_secs} and {MAX_INTERVAL_SECS} seconds",
                if req.recurring {
                    "interval_secs"
                } else {
                    "delay_secs"
                }
            )));
        }
        if let Some(max_runs) = req.max_runs {
            if !req.recurring {
                return Err(Error::Invalid(
                    "max_runs is only valid with recurring interval_secs".into(),
                ));
            }
            if !(1..=MAX_RECURRING_RUNS).contains(&max_runs) {
                return Err(Error::Invalid(format!(
                    "max_runs must be between 1 and {MAX_RECURRING_RUNS}"
                )));
            }
        }
        let client_request_id = match req.client_request_id {
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return Err(Error::Invalid(
                        "client_request_id must not be empty when provided".into(),
                    ));
                }
                Some(trimmed.to_owned())
            }
            None => None,
        };

        let created = {
            let mut store = self.inner.store.lock().unwrap();
            let shell = self.inner.restrict_subscriptions(store.shell()?);
            let caller = shell
                .threads
                .iter()
                .find(|t| t.id == caller_thread_id)
                .ok_or_else(|| Error::NotFound(format!("thread {caller_thread_id}")))?;
            if caller.archived {
                return Err(Error::Invalid(format!(
                    "thread {caller_thread_id} is archived"
                )));
            }
            let caller_domain = thread_domain_id(&shell, caller)?;
            if caller_domain != expected_domain {
                return Err(Error::Invalid("thread authorization domain changed".into()));
            }
            let caller_hop = store.wakeup_hop(caller_thread_id)?;
            if caller_hop >= MAX_WAKEUP_HOPS {
                return Err(Error::Invalid(format!(
                    "schedule refused: thread {caller_thread_id} reached the {MAX_WAKEUP_HOPS}-hop autonomous wakeup limit; wait for a human turn"
                )));
            }
            let now = now_ms();
            let delay_ms = (req.interval_secs as i64).saturating_mul(1000);
            let task = ScheduledTask {
                id: new_id(),
                thread_id: caller_thread_id.to_owned(),
                client_request_id,
                pinned_domain: caller_domain.map(str::to_owned),
                fire_hop: caller_hop.saturating_add(1).min(MAX_WAKEUP_HOPS),
                prompt: prompt.to_owned(),
                interval_secs: req.interval_secs,
                recurring: req.recurring,
                max_runs: if req.recurring { req.max_runs } else { Some(1) },
                runs: 0,
                next_fire_at: now.saturating_add(delay_ms),
                last_fired_at: None,
                created_at: now,
                cancelled_at: None,
                cancel_reason: None,
            };
            store.create_schedule(&task, MAX_ACTIVE_PER_THREAD)?
        };
        if !created.1 {
            self.inner.schedule_wake.notify_one();
        }
        Ok(created)
    }

    /// List scheduled tasks belonging strictly to `caller_thread_id` and its current pinned
    /// authorization domain, validating the grant's expected domain under the store lock so
    /// domain reassignment never exposes historical prompts from a prior domain.
    pub fn list_schedules_for_agent(
        &self,
        caller_thread_id: &str,
        expected_domain: Option<&str>,
        include_inactive: bool,
    ) -> Result<Vec<ScheduledTask>> {
        let store = self.inner.store.lock().unwrap();
        let shell = self.inner.restrict_subscriptions(store.shell()?);
        let caller = shell
            .threads
            .iter()
            .find(|t| t.id == caller_thread_id)
            .ok_or_else(|| Error::NotFound(format!("thread {caller_thread_id}")))?;
        let caller_domain = thread_domain_id(&shell, caller)?;
        if caller_domain != expected_domain {
            return Err(Error::Invalid("thread authorization domain changed".into()));
        }
        Ok(store.list_schedules(
            Some(caller_thread_id),
            Some(caller_domain),
            include_inactive,
        )?)
    }

    /// Cancel an active scheduled task owned by `caller_thread_id` in its current pinned domain,
    /// validating the grant's expected domain under the store lock. Returns `false` for absent,
    /// already inactive, foreign-thread, or prior-domain schedules (avoiding existence oracles).
    pub fn cancel_schedule_for_agent(
        &self,
        caller_thread_id: &str,
        expected_domain: Option<&str>,
        schedule_id: &str,
    ) -> Result<bool> {
        let schedule_id = schedule_id.trim();
        if schedule_id.is_empty() {
            return Err(Error::Invalid(
                "schedule_cancel requires a non-empty schedule_id".into(),
            ));
        }
        let cancelled = {
            let store = self.inner.store.lock().unwrap();
            let shell = self.inner.restrict_subscriptions(store.shell()?);
            let caller = shell
                .threads
                .iter()
                .find(|t| t.id == caller_thread_id)
                .ok_or_else(|| Error::NotFound(format!("thread {caller_thread_id}")))?;
            let caller_domain = thread_domain_id(&shell, caller)?;
            if caller_domain != expected_domain {
                return Err(Error::Invalid("thread authorization domain changed".into()));
            }
            store.cancel_schedule(
                schedule_id,
                Some(caller_thread_id),
                Some(caller_domain),
                now_ms(),
                "agent_cancelled",
            )?
        };
        if cancelled {
            self.inner.schedule_wake.notify_one();
        }
        Ok(cancelled)
    }

    /// Owner/client listing of scheduled tasks, optionally filtered to one thread.
    pub fn list_schedules(
        &self,
        thread_id: Option<&str>,
        include_inactive: bool,
    ) -> Result<Vec<ScheduledTask>> {
        Ok(self
            .inner
            .store
            .lock()
            .unwrap()
            .list_schedules(thread_id, None, include_inactive)?)
    }

    /// Owner/client cancellation of an active scheduled task by exact id.
    pub fn cancel_schedule(&self, schedule_id: &str) -> Result<bool> {
        let schedule_id = schedule_id.trim();
        if schedule_id.is_empty() {
            return Err(Error::Invalid(
                "schedule.cancel requires a non-empty schedule_id".into(),
            ));
        }
        let cancelled = self.inner.store.lock().unwrap().cancel_schedule(
            schedule_id,
            None,
            None,
            now_ms(),
            "user_cancelled",
        )?;
        if cancelled {
            self.inner.schedule_wake.notify_one();
        }
        Ok(cancelled)
    }

    /// The thread a schedule belongs to, for thread-narrowed WS token authorization.
    pub fn schedule_thread(&self, schedule_id: &str) -> Option<String> {
        self.inner
            .store
            .lock()
            .unwrap()
            .get_schedule(schedule_id)
            .ok()
            .flatten()
            .map(|t| t.thread_id)
    }

    /// Earliest `next_fire_at` across all active schedules.
    pub(super) fn next_schedule_fire_at(&self) -> Result<Option<i64>> {
        Ok(self.inner.store.lock().unwrap().next_schedule_fire_at()?)
    }

    /// Start the background scheduler loop at most once (invoked by [`Engine::recover`] after
    /// startup declarative configuration and interrupted-turn recovery have completed).
    pub(super) fn start_scheduler(&self) {
        if self
            .inner
            .scheduler_started
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let weak = Arc::downgrade(&self.inner);
        let wake = self.inner.schedule_wake.clone();
        tokio::spawn(async move {
            loop {
                let Some(inner) = weak.upgrade() else { break };
                if inner.shutting_down.load(Ordering::SeqCst) {
                    break;
                }
                let eng = Engine { inner };
                let tick_err = match eng.fire_due_schedules(now_ms()) {
                    Ok(_) => false,
                    Err(e) => {
                        tracing::warn!(error = %e, "scheduled task tick failed");
                        true
                    }
                };
                let next = match eng.next_schedule_fire_at() {
                    Ok(at) => at,
                    Err(e) => {
                        tracing::warn!(error = %e, "scheduled task deadline query failed");
                        drop(eng);
                        tokio::select! {
                            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                            _ = wake.notified() => {}
                        }
                        continue;
                    }
                };
                drop(eng);
                if tick_err {
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                        _ = wake.notified() => {}
                    }
                    continue;
                }
                match next {
                    Some(at) => {
                        let delay_ms = at.saturating_sub(now_ms()).max(0) as u64;
                        if delay_ms == 0 {
                            tokio::task::yield_now().await;
                            continue;
                        }
                        let sleep = Duration::from_millis(delay_ms.min(60_000));
                        tokio::select! {
                            _ = tokio::time::sleep(sleep) => {}
                            _ = wake.notified() => {}
                        }
                    }
                    None => {
                        wake.notified().await;
                    }
                }
            }
        });
    }

    /// Evaluate and fire all due schedules at or before `now` (unix ms).
    /// Returns the number of schedules fired. Exposed for deterministic testing as well as
    /// the background scheduler loop.
    ///
    /// Broadcasts `Push::Event` and wakes `idle` immediately after each committed tick while
    /// holding the store lock so sequence ordering matches normal engine commits and partial
    /// batch errors never strand already-committed prompts.
    pub fn fire_due_schedules(&self, now: i64) -> Result<usize> {
        if self.inner.shutting_down.load(Ordering::SeqCst) {
            return Ok(0);
        }
        let mut store = self.inner.store.lock().unwrap();
        if self.inner.shutting_down.load(Ordering::SeqCst) {
            return Ok(0);
        }
        let due = store.due_schedules(now, 64)?;
        if due.is_empty() {
            return Ok(0);
        }
        let shell = self.inner.restrict_subscriptions(store.shell()?);
        let since_ms = now.saturating_sub(WAKEUP_WINDOW_MS);
        let mut fired = 0;
        for task in due {
            let Some(thread) = shell.threads.iter().find(|t| t.id == task.thread_id) else {
                store.cancel_schedule(&task.id, None, None, now, "thread_deleted")?;
                continue;
            };
            if thread.archived {
                store.cancel_schedule(&task.id, None, None, now, "thread_archived")?;
                continue;
            }
            let domain_ok = match thread_domain_id(&shell, thread) {
                Ok(cur) => cur == task.pinned_domain.as_deref(),
                Err(_) => false,
            };
            if !domain_ok {
                store.cancel_schedule(&task.id, None, None, now, "domain_changed")?;
                continue;
            }
            let current_hop = store.wakeup_hop(&task.thread_id)?;
            if current_hop >= MAX_WAKEUP_HOPS {
                store.cancel_schedule(&task.id, None, None, now, "wakeup_hop_limit")?;
                continue;
            }
            if store.recent_wakeup_count(&task.thread_id, since_ms)? >= MAX_WAKEUPS_PER_WINDOW {
                store.defer_schedule(
                    &task.id,
                    task.next_fire_at,
                    now.saturating_add(BUDGET_DEFER_MS),
                )?;
                continue;
            }
            let hop = current_hop
                .saturating_add(1)
                .max(task.fire_hop)
                .min(MAX_WAKEUP_HOPS);
            let message_id = new_id();
            let event = Event::MessageQueued {
                thread_id: task.thread_id.clone(),
                message_id: message_id.clone(),
                text: task.prompt.clone(),
                sender: Some(Sender::Agent {
                    thread_id: task.thread_id.clone(),
                    title: "Scheduled task".into(),
                }),
                review: false,
            };
            let wakeup = WakeupCommit {
                queued_wakeups: vec![(task.thread_id.clone(), message_id, hop)],
                prune_before_ms: Some(since_ms),
                ..Default::default()
            };
            if let Some(stored) =
                store.fire_schedule(&task.id, task.next_fire_at, now, event, &wakeup)?
            {
                let _ = self.inner.pushes.send(Push::Event(stored));
                let _ = self.inner.idle.send(task.thread_id);
                fired += 1;
            }
        }
        Ok(fired)
    }
}
