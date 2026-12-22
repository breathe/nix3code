//! Agent-facing orchestration operations invoked via the local authenticated MCP endpoint:
//! domain-scoped thread search/read, permission-bounded child thread delegation, and in-memory
//! interactive secret requests (never persisted to SQLite).

use std::path::PathBuf;
use std::time::Duration;

use nc_protocol::{Event, Resolution, Shell, ThreadDetail};
use nc_store::ThreadSearchHit;
use serde_json::json;
use tokio::sync::oneshot;

use super::{Engine, Error, Result, new_id};

fn permission_rank(mode: &str) -> Result<u8> {
    match mode {
        "plan" => Ok(0),
        "default" => Ok(1),
        "acceptEdits" => Ok(2),
        "auto" => Ok(3),
        "bypassPermissions" => Ok(4),
        other => Err(Error::Invalid(format!("unknown permission mode {other:?}"))),
    }
}

fn thread_domain_id<'a>(shell: &'a Shell, project_id: &str) -> Option<&'a str> {
    let project = shell.projects.iter().find(|p| p.id == project_id)?;
    shell.domain_of(&project.path).map(|d| d.id.as_str())
}

impl Engine {
    /// Search threads strictly within the caller thread's authorization domain.
    pub fn search_threads_in_domain(
        &self,
        caller_thread_id: &str,
        query: &str,
        limit: usize,
    ) -> Result<Vec<ThreadSearchHit>> {
        let shell = self.shell()?;
        let caller = shell
            .threads
            .iter()
            .find(|t| t.id == caller_thread_id)
            .ok_or_else(|| Error::NotFound(format!("thread {caller_thread_id}")))?;
        let caller_domain = thread_domain_id(&shell, &caller.project_id);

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
            .filter(|hit| thread_domain_id(&shell, &hit.project_id) == caller_domain)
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
        let shell = self.shell()?;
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
        if thread_domain_id(&shell, &caller.project_id)
            != thread_domain_id(&shell, &target.project_id)
        {
            return Err(Error::Invalid(format!(
                "thread {target_thread_id} belongs to another authorization domain"
            )));
        }
        self.thread(target_thread_id)?
            .ok_or_else(|| Error::NotFound(format!("thread {target_thread_id}")))
    }

    /// Launch a child thread delegated from `parent_thread_id` in the same project, account,
    /// and authorization domain. The child's permission mode may narrow the parent's mode,
    /// never widen it (`plan` <= `default` <= `acceptEdits` <= `auto` <= `bypassPermissions`).
    pub async fn delegate_child_thread(
        &self,
        parent_thread_id: &str,
        task: &str,
        title: Option<&str>,
        worktree: bool,
        permission_mode: Option<&str>,
    ) -> Result<(String, String)> {
        if task.trim().is_empty() {
            return Err(Error::Invalid(
                "delegate_task requires a non-empty task".into(),
            ));
        }
        let parent_detail = self
            .thread(parent_thread_id)?
            .ok_or_else(|| Error::NotFound(format!("thread {parent_thread_id}")))?;
        let parent = &parent_detail.thread;
        let project = self.project_of(parent)?;

        let parent_rank = permission_rank(&parent.permission_mode)?;
        let effective_mode = match permission_mode {
            Some(requested) => {
                let req_rank = permission_rank(requested)?;
                if req_rank > parent_rank {
                    return Err(Error::Invalid(format!(
                        "child permission mode {requested:?} cannot exceed parent mode {:?}",
                        parent.permission_mode
                    )));
                }
                requested.to_owned()
            }
            None => parent.permission_mode.clone(),
        };

        let child_title = title
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                let first = task.lines().next().unwrap_or(task).trim();
                let mut t: String = first.chars().take(60).collect();
                if first.chars().count() > 60 {
                    t.push('…');
                }
                t
            });

        let wt = if worktree {
            Some(
                self.make_worktree(&PathBuf::from(&project.path), &child_title)
                    .await?,
            )
        } else {
            None
        };

        let child_id = self.create_thread_with_mode(
            &parent.project_id,
            &parent.account_id,
            &child_title,
            &parent.model,
            &parent.add_dirs,
            wt,
            Some(&effective_mode),
        )?;
        let turn_id = self.send(&child_id, task).await?;
        Ok((child_id, turn_id))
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
