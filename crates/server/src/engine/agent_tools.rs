//! Agent-facing orchestration operations invoked via the local authenticated MCP endpoint:
//! domain-scoped thread search/list/read, bounded peer `thread_send`, linked cross-provider
//! child delegation (`delegate_task` + reactive completion wakeup + `task_status`/`task_cancel`),
//! and in-memory interactive secret requests (never persisted to SQLite).

use std::path::{Path, PathBuf};

use std::time::Duration;

use nc_protocol::{Event, ItemKind, Resolution, Sender, Shell, Thread, ThreadDetail, TurnStatus};
use nc_store::ThreadSearchHit;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::oneshot;

use super::{Engine, Error, Inner, Result, new_id, now_ms};

/// Maximum consecutive agent-to-agent hops (delegations / peer sends / wakeups) without an
/// intervening human user turn. Prevents infinite ping-pong wakeup loops.
pub(crate) const MAX_WAKEUP_HOPS: u8 = 4;
/// Maximum agent-initiated messages/wakeups delivered to any single thread within the rolling window.
const MAX_WAKEUPS_PER_WINDOW: usize = 16;
const WAKEUP_WINDOW_MS: i64 = 5 * 60 * 1000;

/// Cached delivery receipt returned by `thread_send` (and replayed on `client_request_id` retry).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendReceipt {
    pub thread_id: String,
    pub id: String,
    /// `"started"`, `"steered"`, or `"queued"`.
    pub delivery: String,
    pub deduplicated: bool,
}

/// Compact summary row returned by `thread_list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadListEntry {
    pub id: String,
    pub title: String,
    pub project_id: String,
    pub account_id: String,
    pub provider: String,
    pub model: String,
    pub permission_mode: String,
    pub status: nc_protocol::ThreadStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_thread_id: Option<String>,
    pub pending_requests: u32,
    pub archived: bool,
    pub updated_at: i64,
}

/// Compact status view returned by `task_status`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskStatus {
    pub thread_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_thread_id: Option<String>,
    pub title: String,
    pub status: nc_protocol::ThreadStatus,
    pub pending_requests: u32,
    pub queued_count: usize,
    pub turns: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_turn_status: Option<TurnStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_turn_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

/// Parameters for `delegate_task`.
#[derive(Debug, Clone, Default)]
pub struct DelegateRequest<'a> {
    pub task: &'a str,
    pub title: Option<&'a str>,
    pub worktree: bool,
    pub permission_mode: Option<&'a str>,
    pub provider: Option<&'a str>,
    pub account_id: Option<&'a str>,
    pub model: Option<&'a str>,
}

fn validate_mode(mode: &str) -> Result<()> {
    match mode {
        "plan" | "default" | "acceptEdits" | "auto" | "bypassPermissions" => Ok(()),
        other => Err(Error::Invalid(format!("unknown permission mode {other:?}"))),
    }
}

/// Verify that `target_mode` on `target_provider` does not exceed `caller_mode` on
/// `caller_provider`. Enforces the strict partial order:
///   plan < default < {acceptEdits, auto} < bypassPermissions
/// `acceptEdits` and `auto` are incomparable (neither strictly narrows the other); unknown
/// or incomparable pairs fail closed.
fn check_permission_bound(
    caller_provider: &str,
    caller_mode: &str,
    target_provider: &str,
    target_mode: &str,
) -> Result<()> {
    validate_mode(caller_mode)?;
    validate_mode(target_mode)?;
    let allowed = match (caller_mode, target_mode) {
        (_, "plan") => true,
        ("plan", _) => false,
        (_, "default") => true,
        ("bypassPermissions", _) => true,
        (c, t) if c == t => true,
        _ => false,
    };
    if !allowed {
        return Err(Error::Invalid(format!(
            "target permission mode {target_mode:?} ({target_provider}) cannot exceed caller mode {caller_mode:?} ({caller_provider})"
        )));
    }
    Ok(())
}

// Re-check both ends on every interaction. A project alone cannot authorize
// a session whose subscription has since left the domain.
pub(super) fn thread_domain_id<'a>(
    shell: &'a Shell,
    thread: &'a Thread,
) -> Result<Option<&'a str>> {
    let account = shell
        .accounts
        .iter()
        .find(|a| a.id == thread.account_id)
        .ok_or_else(|| Error::NotFound(format!("account {}", thread.account_id)))?;
    let project = shell
        .projects
        .iter()
        .find(|p| p.id == thread.project_id)
        .ok_or_else(|| Error::NotFound(format!("project {}", thread.project_id)))?;
    Ok(Engine::same_domain(
        shell,
        account,
        std::iter::once(project.path.as_str()).chain(thread.add_dirs.iter().map(String::as_str)),
    )?
    .map(|d| d.id.as_str()))
}

fn thread_roots<'a>(shell: &'a Shell, thread: &'a Thread) -> Result<Vec<&'a Path>> {
    let project = shell
        .projects
        .iter()
        .find(|p| p.id == thread.project_id)
        .ok_or_else(|| Error::NotFound(format!("project {}", thread.project_id)))?;
    let mut roots = vec![Path::new(&project.path)];
    for dir in &thread.add_dirs {
        roots.push(Path::new(dir));
    }
    Ok(roots)
}

/// True when every directory reachable by `target` is inside (or equal to) a directory
/// reachable by `caller`. Prevents relay laundering across unrelated repositories.
fn reach_is_subset(shell: &Shell, caller: &Thread, target: &Thread) -> Result<bool> {
    let caller_roots = thread_roots(shell, caller)?;
    let target_roots = thread_roots(shell, target)?;
    Ok(target_roots
        .iter()
        .all(|t| caller_roots.iter().any(|c| t.starts_with(c))))
}

fn account_provider<'a>(shell: &'a Shell, account_id: &str) -> Result<&'a str> {
    shell
        .accounts
        .iter()
        .find(|a| a.id == account_id)
        .map(|a| a.provider.as_str())
        .ok_or_else(|| Error::NotFound(format!("account {account_id}")))
}

fn send_pair<'a>(
    shell: &'a Shell,
    caller_thread_id: &str,
    target_thread_id: &str,
) -> Result<(&'a Thread, &'a Thread)> {
    let caller = shell
        .threads
        .iter()
        .find(|t| t.id == caller_thread_id)
        .ok_or_else(|| Error::NotFound(format!("thread {caller_thread_id}")))?;
    let target = shell
        .threads
        .iter()
        .find(|t| t.id == target_thread_id)
        .ok_or_else(|| Error::NotFound(format!("thread {target_thread_id}")))?;

    let caller_domain = thread_domain_id(shell, caller)?;
    let target_domain = thread_domain_id(shell, target)?;
    if caller_domain != target_domain {
        return Err(Error::Invalid(format!(
            "thread {target_thread_id} belongs to another authorization domain"
        )));
    }
    if !reach_is_subset(shell, caller, target)? {
        return Err(Error::Invalid(format!(
            "thread {target_thread_id} can reach directories outside caller thread {caller_thread_id}"
        )));
    }

    let caller_provider = account_provider(shell, &caller.account_id)?;
    let target_provider = account_provider(shell, &target.account_id)?;
    check_permission_bound(
        caller_provider,
        &caller.permission_mode,
        target_provider,
        &target.permission_mode,
    )?;

    Ok((caller, target))
}

fn review_pair<'a>(
    shell: &'a Shell,
    caller_id: &str,
    target_id: &str,
) -> Result<(&'a Thread, &'a Thread)> {
    let (caller, target) = send_pair(shell, caller_id, target_id)?;
    if caller.id == target.id
        || caller.archived
        || target.archived
        || target.parent_thread_id.is_some()
    {
        return Err(Error::Invalid("request a review from a separate active peer; delegated children already notify their parent".into()));
    }
    Ok((caller, target))
}

type SendKey = (String, String, String);
type SendWatchRx = tokio::sync::watch::Receiver<Option<std::result::Result<SendReceipt, String>>>;
type SendWatchTx = tokio::sync::watch::Sender<Option<std::result::Result<SendReceipt, String>>>;

struct InFlightSendGuard {
    map: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<SendKey, SendWatchRx>>>,
    key: SendKey,
    tx: Option<SendWatchTx>,
}

impl InFlightSendGuard {
    fn finish(mut self, result: std::result::Result<SendReceipt, String>) {
        self.map.lock().unwrap().remove(&self.key);
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Some(result));
        }
    }
}

impl Drop for InFlightSendGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            self.map.lock().unwrap().remove(&self.key);
            let _ = tx.send(Some(Err("thread_send cancelled before completion".into())));
        }
    }
}

fn last_assistant_summary_for_turn(
    detail: &ThreadDetail,
    turn_id: Option<&str>,
    max_chars: usize,
) -> Option<String> {
    let text = detail
        .items
        .iter()
        .rev()
        .find(|i| {
            i.kind == ItemKind::AssistantText
                && turn_id.is_none_or(|tid| i.turn_id == tid)
                && !i.text.trim().is_empty()
        })
        .map(|i| i.text.trim())?;
    let mut out: String = text.chars().take(max_chars).collect();
    if text.chars().count() > max_chars {
        out.push('…');
    }
    Some(out)
}

impl Inner {
    /// Enforce hop-depth and per-target rolling-window budget for an agent-initiated send/wakeup.
    fn check_wakeup_budget(&self, caller_thread_id: &str, target_thread_id: &str) -> Result<u8> {
        let caller_hop = self
            .turn_hops
            .lock()
            .unwrap()
            .get(caller_thread_id)
            .copied()
            .unwrap_or(0);
        let next_hop = caller_hop.saturating_add(1);
        if next_hop > MAX_WAKEUP_HOPS {
            return Err(Error::Invalid(format!(
                "agent wakeup hop limit ({MAX_WAKEUP_HOPS}) reached; human turn required to continue"
            )));
        }
        let now = now_ms();
        let mut budget = self.wakeup_budget.lock().unwrap();
        let entry = budget.entry(target_thread_id.to_owned()).or_default();
        entry.retain(|&ts| now - ts <= WAKEUP_WINDOW_MS);
        if entry.len() >= MAX_WAKEUPS_PER_WINDOW {
            return Err(Error::Invalid(format!(
                "agent wakeup budget ({MAX_WAKEUPS_PER_WINDOW} per 5m) exceeded for thread {target_thread_id}"
            )));
        }
        Ok(next_hop)
    }

    // The store lock serializes this check and the post-commit accounting.
    // Promotion of a queued message has already been charged at intake.
    pub(super) fn intake_wakeup(&self, events: &[Event]) -> Result<Option<u8>> {
        match events {
            [
                Event::MessageQueued {
                    thread_id,
                    sender:
                        Some(Sender::Agent {
                            thread_id: caller, ..
                        }),
                    ..
                },
                ..,
            ]
            | [
                Event::TurnStarted {
                    thread_id,
                    sender:
                        Some(Sender::Agent {
                            thread_id: caller, ..
                        }),
                    ..
                },
                ..,
            ] if !matches!(events.last(), Some(Event::MessageUnqueued { .. })) => {
                self.check_wakeup_budget(caller, thread_id).map(Some)
            }
            _ => Ok(None),
        }
    }

    pub(super) fn record_wakeup(&self, target: &str, hop: u8) {
        self.wakeup_budget
            .lock()
            .unwrap()
            .entry(target.to_owned())
            .or_default()
            .push(now_ms());
        self.turn_hops
            .lock()
            .unwrap()
            .insert(target.to_owned(), hop);
    }

    /// Construct a peer or parent queue event while the engine holds its store
    /// lock. The pump has flushed assistant text before reporting TurnEnded.
    /// The same commit ends the turn and records the result for recovery.
    pub(super) fn completion_notice(
        &self,
        store: &nc_store::Store,
        event: &Event,
    ) -> Result<Option<(Event, u8)>> {
        let Event::TurnEnded {
            thread_id,
            turn_id,
            outcome,
            error,
            ..
        } = event
        else {
            return Ok(None);
        };
        if self.suppressed_wakeups.lock().unwrap().contains(turn_id) {
            return Ok(None);
        }
        if let Some((recipient, delivery)) = store.review_recipient(thread_id, turn_id)? {
            let shell = self.restrict_subscriptions(store.shell()?);
            // A refused return retires the binding without blocking TurnEnded.
            let allowed = review_pair(&shell, &recipient, thread_id)
                .and_then(|_| self.check_wakeup_budget(thread_id, &recipient));
            let hop = match allowed {
                Ok(hop) => hop,
                Err(e) => {
                    tracing::warn!(%turn_id,error=%e,"skipping review notice");
                    return Ok(None);
                }
            };
            let Some(detail) = store.thread(thread_id)? else {
                return Ok(None);
            };
            if detail.thread.active_turn_id.as_deref() != Some(turn_id) {
                return Ok(None);
            }
            let mut text = format!("Review of message {delivery} (turn {turn_id}) {outcome:?}.");
            if matches!(outcome, nc_protocol::Outcome::Completed)
                && let Some(summary) = last_assistant_summary_for_turn(&detail, Some(turn_id), 1500)
            {
                text.push_str("\n\n");
                text.push_str(&summary);
            }
            return Ok(Some((
                Event::MessageQueued {
                    review: false,
                    thread_id: recipient,
                    message_id: new_id(),
                    text,
                    sender: Some(Sender::Agent {
                        thread_id: thread_id.clone(),
                        title: detail.thread.title,
                    }),
                },
                hop,
            )));
        }
        let Some(parent) = store.completion_parent(thread_id, turn_id)? else {
            return Ok(None);
        };
        let Some(child) = store.thread(thread_id)? else {
            return Ok(None);
        };
        let hop = match self.check_wakeup_budget(thread_id, &parent) {
            Ok(hop) => hop,
            Err(e) => {
                tracing::warn!(child = %thread_id, parent = %parent, error = %e, "skipping child completion wakeup (budget/hop cap)");
                return Ok(None);
            }
        };
        let status = match outcome {
            nc_protocol::Outcome::Completed => "completed",
            nc_protocol::Outcome::Interrupted => "interrupted",
            nc_protocol::Outcome::Failed => "failed",
        };
        let mut text = format!(
            "Delegated child thread \"{}\" ({thread_id}) {status}.",
            child.thread.title
        );
        if let Some(err) = error {
            text.push_str(&format!("\nError: {err}"));
        }
        if let Some(summary) = last_assistant_summary_for_turn(&child, Some(turn_id), 1500) {
            text.push_str(&format!("\n\nSummary:\n{summary}"));
        }
        Ok(Some((
            Event::MessageQueued {
                review: false,
                thread_id: parent,
                message_id: new_id(),
                text,
                sender: Some(Sender::Agent {
                    thread_id: thread_id.clone(),
                    title: child.thread.title,
                }),
            },
            hop,
        )))
    }
}

impl Engine {
    /// List threads strictly within the caller thread's authorization domain.
    pub fn list_threads_in_domain(
        &self,
        caller_thread_id: &str,
        project_id: Option<&str>,
        parent_thread_id: Option<&str>,
        include_archived: bool,
        limit: usize,
    ) -> Result<Vec<ThreadListEntry>> {
        let shell = self.execution_shell()?;
        let caller = shell
            .threads
            .iter()
            .find(|t| t.id == caller_thread_id)
            .ok_or_else(|| Error::NotFound(format!("thread {caller_thread_id}")))?;
        let caller_domain = thread_domain_id(&shell, caller)?;

        let entries = shell
            .threads
            .iter()
            .filter(|t| thread_domain_id(&shell, t).is_ok_and(|domain| domain == caller_domain))
            .filter(|t| include_archived || !t.archived)
            .filter(|t| project_id.is_none_or(|p| t.project_id == p))
            .filter(|t| parent_thread_id.is_none_or(|p| t.parent_thread_id.as_deref() == Some(p)))
            .take(limit.clamp(1, 100))
            .map(|t| {
                let provider = shell
                    .accounts
                    .iter()
                    .find(|a| a.id == t.account_id)
                    .map(|a| a.provider.clone())
                    .unwrap_or_default();
                ThreadListEntry {
                    id: t.id.clone(),
                    title: t.title.clone(),
                    project_id: t.project_id.clone(),
                    account_id: t.account_id.clone(),
                    provider,
                    model: t.model.clone(),
                    permission_mode: t.permission_mode.clone(),
                    status: t.status,
                    parent_thread_id: t.parent_thread_id.clone(),
                    pending_requests: t.pending_requests,
                    archived: t.archived,
                    updated_at: t.updated_at,
                }
            })
            .collect();
        Ok(entries)
    }

    /// Search threads strictly within the caller thread's authorization domain.
    pub fn search_threads_in_domain(
        &self,
        caller_thread_id: &str,
        query: &str,
        limit: usize,
    ) -> Result<Vec<ThreadSearchHit>> {
        let shell = self.execution_shell()?;
        let caller = shell
            .threads
            .iter()
            .find(|t| t.id == caller_thread_id)
            .ok_or_else(|| Error::NotFound(format!("thread {caller_thread_id}")))?;
        let caller_domain = thread_domain_id(&shell, caller)?;

        // Fetch extra candidates so domain filtering doesn't starve the requested limit.
        let fetch = limit.clamp(1, 50).saturating_mul(4).min(100);
        let hits = self
            .inner
            .store
            .lock()
            .unwrap()
            .search_threads(query, fetch)?;
        let filtered = hits
            .into_iter()
            .filter(|hit| {
                shell
                    .threads
                    .iter()
                    .find(|t| t.id == hit.thread_id)
                    .is_some_and(|t| {
                        thread_domain_id(&shell, t).is_ok_and(|domain| domain == caller_domain)
                    })
            })
            .take(limit.clamp(1, 50))
            .collect();
        Ok(filtered)
    }

    /// Read a thread on behalf of `caller_thread_id`, enforcing that both threads belong to
    /// the same authorization domain (or both are outside any domain).
    pub fn read_thread_for_agent(
        &self,
        caller_thread_id: &str,
        target_thread_id: &str,
    ) -> Result<ThreadDetail> {
        let shell = self.execution_shell()?;
        let caller = shell
            .threads
            .iter()
            .find(|t| t.id == caller_thread_id)
            .ok_or_else(|| Error::NotFound(format!("thread {caller_thread_id}")))?;
        let target = shell
            .threads
            .iter()
            .find(|t| t.id == target_thread_id)
            .ok_or_else(|| Error::NotFound(format!("thread {target_thread_id}")))?;
        if thread_domain_id(&shell, caller)? != thread_domain_id(&shell, target)? {
            return Err(Error::Invalid(format!(
                "thread {target_thread_id} belongs to another authorization domain"
            )));
        }
        self.thread(target_thread_id)?
            .ok_or_else(|| Error::NotFound(format!("thread {target_thread_id}")))
    }

    /// Register the return address and queue the request under one writer lock.
    /// Only an authenticated caller with both send and read may opt in via MCP.
    pub fn queue_review(
        &self,
        caller_id: &str,
        target_id: &str,
        message: &str,
        request_id: &str,
    ) -> Result<SendReceipt> {
        let request_id = request_id.trim();
        if request_id.is_empty() || message.trim().is_empty() {
            return Err(Error::Invalid(
                "review requires a message and client_request_id".into(),
            ));
        }
        let mut store = self.inner.store.lock().unwrap();
        let shell = self.inner.restrict_subscriptions(store.shell()?);
        let (caller, target) = review_pair(&shell, caller_id, target_id)?;
        if let Some((id, delivery, review)) =
            store.get_send_receipt(caller_id, target_id, request_id)?
        {
            if !review {
                return Err(Error::Invalid(
                    "client_request_id already used without notification".into(),
                ));
            }
            return Ok(SendReceipt {
                thread_id: target.id.clone(),
                id,
                delivery,
                deduplicated: true,
            });
        }
        let id = new_id();
        let event = Event::MessageQueued {
            review: true,
            thread_id: target.id.clone(),
            message_id: id.clone(),
            text: message.trim().to_owned(),
            sender: Some(Sender::Agent {
                thread_id: caller.id.clone(),
                title: caller.title.clone(),
            }),
        };
        self.inner
            .append_locked(&mut store, vec![event], Some(request_id))?;
        let _ = self.inner.idle.send(target.id.clone());
        Ok(SendReceipt {
            thread_id: target.id.clone(),
            id,
            delivery: "queued".into(),
            deduplicated: false,
        })
    }

    /// Send a server-stamped agent message from `caller_thread_id` to `target_thread_id`.
    /// Enforces same authorization domain, target reach subset (anti-relay-laundering),
    /// fail-closed cross-provider permission bounds, idempotency via `client_request_id`,
    /// and hop/budget limits.
    pub async fn send_to_thread(
        &self,
        caller_thread_id: &str,
        target_thread_id: &str,
        message: &str,
        mode: &str,
        client_request_id: Option<&str>,
    ) -> Result<SendReceipt> {
        let message = message.trim();
        if message.is_empty() {
            return Err(Error::Invalid(
                "thread_send requires a non-empty message".into(),
            ));
        }
        if caller_thread_id == target_thread_id {
            return Err(Error::Invalid(
                "thread_send cannot target the calling thread itself".into(),
            ));
        }
        if !matches!(mode, "auto" | "queue" | "steer") {
            return Err(Error::Invalid(format!(
                "unsupported thread_send mode {mode:?} (expected auto, queue, or steer)"
            )));
        }

        let req_key = client_request_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|id| {
                (
                    caller_thread_id.to_owned(),
                    target_thread_id.to_owned(),
                    id.to_owned(),
                )
            });

        // Coordinate concurrent retries and check SQLite-persisted receipts atomically so
        // simultaneous calls with the same `client_request_id` cannot duplicate delivery, and
        // retries after a server restart still return the original receipt.
        let mut inflight_guard: Option<InFlightSendGuard> = None;
        if let Some(ref key) = req_key {
            let existing_rx = {
                let mut inflight = self.inner.in_flight_sends.lock().unwrap();
                if let Some(rx) = inflight.get(key) {
                    Some(rx.clone())
                } else {
                    if let Some((id, delivery, review)) = self
                        .inner
                        .store
                        .lock()
                        .unwrap()
                        .get_send_receipt(&key.0, &key.1, &key.2)?
                    {
                        if review {
                            return Err(Error::Invalid(
                                "client_request_id already used for a review".into(),
                            ));
                        }
                        return Ok(SendReceipt {
                            thread_id: target_thread_id.to_owned(),
                            id,
                            delivery,
                            deduplicated: true,
                        });
                    }
                    let (tx, rx) = tokio::sync::watch::channel(None);
                    inflight.insert(key.clone(), rx);
                    inflight_guard = Some(InFlightSendGuard {
                        map: self.inner.in_flight_sends.clone(),
                        key: key.clone(),
                        tx: Some(tx),
                    });
                    None
                }
            };
            if let Some(mut rx) = existing_rx {
                let outcome = loop {
                    if let Some(res) = rx.borrow().clone() {
                        break res;
                    }
                    if rx.changed().await.is_err() {
                        break Err("in-flight thread_send leader dropped".into());
                    }
                };
                return match outcome {
                    Ok(prev) => Ok(SendReceipt {
                        deduplicated: true,
                        ..prev
                    }),
                    Err(err) => Err(Error::Invalid(err)),
                };
            }
        }

        let result = self
            .execute_thread_send(
                caller_thread_id,
                target_thread_id,
                message,
                mode,
                req_key.as_ref().map(|k| k.2.as_str()),
            )
            .await;

        match result {
            Ok(receipt) => {
                if let Some(guard) = inflight_guard {
                    guard.finish(Ok(receipt.clone()));
                }
                Ok(receipt)
            }
            Err(err) => {
                if let Some(guard) = inflight_guard {
                    guard.finish(Err(err.to_string()));
                }
                Err(err)
            }
        }
    }

    async fn execute_thread_send(
        &self,
        caller_thread_id: &str,
        target_thread_id: &str,
        message: &str,
        mode: &str,
        request_id: Option<&str>,
    ) -> Result<SendReceipt> {
        let shell = self.execution_shell()?;
        let (caller, target) = send_pair(&shell, caller_thread_id, target_thread_id)?;
        let sender = Some(Sender::Agent {
            thread_id: caller.id.clone(),
            title: caller.title.clone(),
        });

        let (id, delivery) = match mode {
            "queue" => (
                self.queue_from(target_thread_id, message, sender, request_id)?,
                "queued",
            ),
            "steer" => {
                self.steer_from(target_thread_id, message, sender, request_id)
                    .await?
            }
            _ if target.active_turn_id.is_some() => {
                self.steer_from(target_thread_id, message, sender, request_id)
                    .await?
            }
            _ => {
                self.send_from(target_thread_id, message, sender, request_id)
                    .await?
            }
        };

        Ok(SendReceipt {
            thread_id: target_thread_id.to_owned(),
            id,
            delivery: delivery.into(),
            deduplicated: false,
        })
    }

    /// Launch a linked child thread delegated from `parent_thread_id` in the same project and
    /// authorization domain. Optionally selects a different provider/account/model within the
    /// same domain. The child's permission mode may narrow the parent's mode, never widen it.
    pub async fn delegate_child_thread(
        &self,
        parent_thread_id: &str,
        task: &str,
        title: Option<&str>,
        worktree: bool,
        permission_mode: Option<&str>,
    ) -> Result<(String, String)> {
        self.delegate_child_thread_with(
            parent_thread_id,
            DelegateRequest {
                task,
                title,
                worktree,
                permission_mode,
                provider: None,
                account_id: None,
                model: None,
            },
        )
        .await
    }

    pub async fn delegate_child_thread_with(
        &self,
        parent_thread_id: &str,
        req: DelegateRequest<'_>,
    ) -> Result<(String, String)> {
        if req.task.trim().is_empty() {
            return Err(Error::Invalid(
                "delegate_task requires a non-empty task".into(),
            ));
        }
        let shell = self.execution_shell()?;
        let parent_detail = self
            .thread(parent_thread_id)?
            .ok_or_else(|| Error::NotFound(format!("thread {parent_thread_id}")))?;
        let parent = &parent_detail.thread;
        let project = self.project_of(parent)?;
        let parent_domain = thread_domain_id(&shell, parent)?;
        let parent_provider = account_provider(&shell, &parent.account_id)?;

        // Resolve target account within the same authorization domain.
        let target_account = if let Some(acc_id) = req.account_id {
            let acc = shell
                .accounts
                .iter()
                .find(|a| a.id == acc_id)
                .ok_or_else(|| Error::NotFound(format!("account {acc_id}")))?;
            if req.provider.is_some_and(|kind| kind != acc.provider) {
                return Err(Error::Invalid(
                    "account_id does not match requested provider".into(),
                ));
            }
            if acc.domain_id.as_deref() != parent_domain {
                return Err(Error::Invalid(format!(
                    "account {acc_id} belongs to another authorization domain"
                )));
            }
            acc
        } else if let Some(prov_kind) = req.provider {
            // Prefer a signed-in account for that provider in the same domain.
            let mut candidates: Vec<_> = shell
                .accounts
                .iter()
                .filter(|a| a.provider == prov_kind && a.domain_id.as_deref() == parent_domain)
                .collect();
            if candidates.iter().any(|a| a.signed_in == Some(true)) {
                candidates.retain(|a| a.signed_in == Some(true));
            }
            match candidates.as_slice() {
                [] => {
                    return Err(Error::NotFound(format!(
                        "no {prov_kind} account configured in this authorization domain"
                    )));
                }
                [only] => *only,
                _ => {
                    let choices: Vec<_> = candidates
                        .iter()
                        .map(|a| serde_json::json!({"account_id":a.id,"label":a.label}))
                        .collect();
                    return Err(Error::Invalid(format!(
                        "multiple {prov_kind} accounts in this domain; specify account_id from {}",
                        serde_json::Value::Array(choices)
                    )));
                }
            }
        } else {
            shell
                .accounts
                .iter()
                .find(|a| a.id == parent.account_id)
                .ok_or_else(|| Error::NotFound(format!("account {}", parent.account_id)))?
        };

        let effective_mode = match req.permission_mode {
            Some(requested) => {
                check_permission_bound(
                    parent_provider,
                    &parent.permission_mode,
                    &target_account.provider,
                    requested,
                )?;
                requested.to_owned()
            }
            None => {
                check_permission_bound(
                    parent_provider,
                    &parent.permission_mode,
                    &target_account.provider,
                    &parent.permission_mode,
                )?;
                parent.permission_mode.clone()
            }
        };

        let effective_model = match req.model.map(str::trim).filter(|s| !s.is_empty()) {
            Some(m) => m.to_owned(),
            None if target_account.provider != parent_provider => self
                .inner
                .provider(&target_account.provider)
                .map(|p| p.default_model().to_owned())
                .unwrap_or_else(|_| "default".into()),
            None => parent.model.clone(),
        };

        // Check hop depth before creating the child thread.
        let parent_hop = self
            .inner
            .turn_hops
            .lock()
            .unwrap()
            .get(parent_thread_id)
            .copied()
            .unwrap_or(0);
        if parent_hop.saturating_add(1) > MAX_WAKEUP_HOPS {
            return Err(Error::Invalid(format!(
                "delegation depth limit ({MAX_WAKEUP_HOPS}) reached"
            )));
        }

        let child_title = req
            .title
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                let first = req.task.lines().next().unwrap_or(req.task).trim();
                let mut t: String = first.chars().take(60).collect();
                if first.chars().count() > 60 {
                    t.push('…');
                }
                t
            });

        let wt = if req.worktree {
            Some(
                self.make_worktree(&PathBuf::from(&project.path), &child_title)
                    .await?,
            )
        } else {
            None
        };

        let child_id = self.create_thread_full(
            &parent.project_id,
            &target_account.id,
            &child_title,
            &effective_model,
            &parent.add_dirs,
            wt,
            Some(&effective_mode),
            Some(parent_thread_id),
        )?;

        let sender = Some(Sender::Agent {
            thread_id: parent.id.clone(),
            title: parent.title.clone(),
        });
        let (turn_id, _) = self.send_from(&child_id, req.task, sender, None).await?;
        Ok((child_id, turn_id))
    }

    /// Read compact status for a thread (typically a delegated child) in the caller's domain.
    pub fn task_status(
        &self,
        caller_thread_id: &str,
        target_thread_id: &str,
    ) -> Result<TaskStatus> {
        let detail = self.read_thread_for_agent(caller_thread_id, target_thread_id)?;
        let last_turn = detail.turns.last();
        Ok(TaskStatus {
            thread_id: detail.thread.id.clone(),
            parent_thread_id: detail.thread.parent_thread_id.clone(),
            title: detail.thread.title.clone(),
            status: detail.thread.status,
            pending_requests: detail.thread.pending_requests,
            queued_count: detail.queued.len(),
            turns: detail.turns.len(),
            last_turn_status: last_turn.map(|t| t.status),
            last_turn_error: last_turn.and_then(|t| t.error.clone()),
            summary: last_turn
                .and_then(|t| last_assistant_summary_for_turn(&detail, Some(&t.id), 1500)),
        })
    }

    /// Cancel a direct child thread delegated by `caller_thread_id`: unqueues any pending
    /// messages and interrupts the active turn if running.
    pub async fn cancel_child_task(
        &self,
        caller_thread_id: &str,
        child_thread_id: &str,
    ) -> Result<bool> {
        let detail = self.read_thread_for_agent(caller_thread_id, child_thread_id)?;
        if detail.thread.parent_thread_id.as_deref() != Some(caller_thread_id) {
            return Err(Error::Invalid(format!(
                "thread {child_thread_id} is not a child of {caller_thread_id}"
            )));
        }
        for q in &detail.queued {
            let _ = self.unqueue(child_thread_id, &q.id);
        }
        if let Some(turn_id) = detail.thread.active_turn_id {
            self.inner
                .suppressed_wakeups
                .lock()
                .unwrap()
                .insert(turn_id);
            self.interrupt(child_thread_id).await?;
            Ok(true)
        } else {
            Ok(!detail.queued.is_empty())
        }
    }

    /// Ask the user interactively for a secret via the thread's pending-request channel.
    /// The secret value is delivered directly in memory and is NEVER written to SQLite.
    pub async fn request_secret(
        &self,
        thread_id: &str,
        name: &str,
        prompt: &str,
        timeout: Duration,
    ) -> Result<String> {
        let name = name.trim();
        let prompt = prompt.trim();
        if name.is_empty() || prompt.is_empty() {
            return Err(Error::Invalid(
                "request_secret requires non-empty name and prompt".into(),
            ));
        }
        let detail = self
            .thread(thread_id)?
            .ok_or_else(|| Error::NotFound(format!("thread {thread_id}")))?;
        let Some(turn_id) = detail.thread.active_turn_id else {
            return Err(Error::NotRunning(format!(
                "thread {thread_id} has no running turn for request_secret"
            )));
        };

        let request_id = format!("{turn_id}/secret-{}", new_id());
        let (tx, rx) = oneshot::channel();
        self.inner
            .secret_waiters
            .lock()
            .unwrap()
            .insert(request_id.clone(), tx);

        if let Err(e) = self.inner.append(vec![Event::RequestOpened {
            thread_id: thread_id.to_owned(),
            turn_id,
            request_id: request_id.clone(),
            item_id: None,
            tool_name: "RequestSecret".into(),
            input: json!({
                "name": name,
                "prompt": prompt,
            }),
            description: Some(format!("Secret requested ({name}): {prompt}")),
        }]) {
            self.inner
                .secret_waiters
                .lock()
                .unwrap()
                .remove(&request_id);
            return Err(e);
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(secret))) => Ok(secret),
            Ok(Ok(Err(reason))) => Err(Error::Invalid(reason)),
            Ok(Err(_)) => Err(Error::NotRunning("secret request cancelled".into())),
            Err(_) => {
                self.inner
                    .secret_waiters
                    .lock()
                    .unwrap()
                    .remove(&request_id);
                let _ = self.inner.append(vec![Event::RequestResolved {
                    thread_id: thread_id.to_owned(),
                    request_id,
                    resolution: Resolution::Expired,
                }]);
                Err(Error::Invalid("secret request timed out".into()))
            }
        }
    }
}
