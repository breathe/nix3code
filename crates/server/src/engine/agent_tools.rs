//! Agent-facing orchestration operations invoked via the local authenticated MCP endpoint:
//! shared domain/reach/permission-bound policies, wakeup budgets and completion notices,
//! thread discovery & bounded peer messaging (`messaging`), and linked child delegation
//! & in-memory secrets (`delegation`).

mod delegation;
mod messaging;

use std::path::Path;

use nc_protocol::{Event, ItemKind, Sender, Shell, Thread, ThreadDetail, TurnStatus};
use serde::{Deserialize, Serialize};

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
