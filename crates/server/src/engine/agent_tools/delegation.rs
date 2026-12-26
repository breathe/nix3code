//! Linked cross-provider child delegation (`delegate_task`, `task_status`, `task_cancel`)
//! and in-memory interactive secret prompts (`request_secret`).

use std::path::PathBuf;
use std::time::Duration;

use nc_protocol::{Event, Resolution, Sender};
use serde_json::json;
use tokio::sync::oneshot;

use super::super::{Engine, Error, Result, new_id};
use super::{
    DelegateRequest, MAX_WAKEUP_HOPS, TaskStatus, account_provider, check_permission_bound,
    last_assistant_summary_for_turn, thread_domain_id,
};

impl Engine {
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

        // Check durable hop depth before creating the worktree or child thread.
        let parent_hop = self
            .inner
            .store
            .lock()
            .unwrap()
            .wakeup_hop(parent_thread_id)?;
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

    /// Cancel a direct child thread delegated by `caller_thread_id`: validates caller/child
    /// domain (and optional grant-pinned domain) and parent ownership, atomically unqueues
    /// pending messages and suppresses completion wakeups for the validated active turn in one
    /// SQLite transaction, then interrupts only that exact validated turn.
    pub async fn cancel_child_task(
        &self,
        caller_thread_id: &str,
        expected_domain: Option<Option<&str>>,
        child_thread_id: &str,
    ) -> Result<bool> {
        let (had_queued, active_turn_id) = {
            let mut store = self.inner.store.lock().unwrap();
            let shell = self.inner.restrict_subscriptions(store.shell()?);
            let caller = shell
                .threads
                .iter()
                .find(|t| t.id == caller_thread_id)
                .ok_or_else(|| Error::NotFound(format!("thread {caller_thread_id}")))?;
            let child = shell
                .threads
                .iter()
                .find(|t| t.id == child_thread_id)
                .ok_or_else(|| Error::NotFound(format!("thread {child_thread_id}")))?;
            let caller_domain = thread_domain_id(&shell, caller)?;
            if let Some(pinned) = expected_domain
                && caller_domain != pinned
            {
                return Err(Error::Invalid("thread authorization domain changed".into()));
            }
            if caller_domain != thread_domain_id(&shell, child)? {
                return Err(Error::Invalid(format!(
                    "thread {child_thread_id} belongs to another authorization domain"
                )));
            }
            if child.parent_thread_id.as_deref() != Some(caller_thread_id) {
                return Err(Error::Invalid(format!(
                    "thread {child_thread_id} is not a child of {caller_thread_id}"
                )));
            }
            let detail = store
                .thread(child_thread_id)?
                .ok_or_else(|| Error::NotFound(format!("thread {child_thread_id}")))?;
            let unqueue_events: Vec<Event> = detail
                .queued
                .iter()
                .map(|q| Event::MessageUnqueued {
                    thread_id: child_thread_id.to_owned(),
                    message_id: q.id.clone(),
                    started_turn: None,
                })
                .collect();
            let had_queued = !unqueue_events.is_empty();
            let active_turn_id = detail.thread.active_turn_id.clone();
            if had_queued {
                let suppress = active_turn_id
                    .as_ref()
                    .map(|turn_id| vec![(child_thread_id.to_owned(), turn_id.clone())])
                    .unwrap_or_default();
                self.inner.append_locked_with_suppress(
                    &mut store,
                    unqueue_events,
                    None,
                    suppress,
                )?;
            } else if let Some(ref turn_id) = active_turn_id {
                store.suppress_turn_wakeup(child_thread_id, turn_id)?;
            }
            (had_queued, active_turn_id)
        };
        if let Some(turn_id) = active_turn_id {
            match self.interrupt_turn(child_thread_id, Some(&turn_id)).await {
                Ok(()) | Err(Error::NotRunning(_)) => Ok(true),
                Err(e) => Err(e),
            }
        } else {
            Ok(had_queued)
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
