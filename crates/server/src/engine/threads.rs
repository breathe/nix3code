//! Thread lifecycle, turn execution, message queuing/steering, permission modes, and
//! provider session startup.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64_STD;
use nc_agent::{AgentSession, Decision, StartRequest};
use nc_protocol::wire::ops;
use nc_protocol::{Event, ItemKind, Outcome, Resolution, Sender, Thread, ThreadDetail, Worktree};
use serde_json::json;

/// Maximum attachments accepted on a single composer message.
const MAX_ATTACHMENTS: usize = 8;
/// Maximum decoded size of a single composer attachment (10 MiB).
const MAX_ATTACHMENT_BYTES: usize = 10 * 1024 * 1024;

use super::checkpoints::{checkpoint_ref, workdir};
use super::pump::{provider_request_id, pump, record};
use super::{Engine, Error, Inner, Result, new_id};

impl Engine {
    /// Start a thread with its first message. `path` becomes a project if it isn't one yet;
    /// the title is the message's first line. Returns the thread and turn ids.
    pub async fn start_thread(
        &self,
        path: &Path,
        add_dirs: &[String],
        account_id: &str,
        model: &str,
        text: &str,
        worktree: bool,
    ) -> Result<(String, String)> {
        self.start_thread_with_mode(path, add_dirs, account_id, model, text, worktree, None)
            .await
    }

    /// Like [`Engine::start_thread`], with an optional per-thread `permission_mode`.
    #[allow(clippy::too_many_arguments)]
    pub async fn start_thread_with_mode(
        &self,
        path: &Path,
        add_dirs: &[String],
        account_id: &str,
        model: &str,
        text: &str,
        worktree: bool,
        permission_mode: Option<&str>,
    ) -> Result<(String, String)> {
        self.start_thread_with_attachments(
            path,
            add_dirs,
            account_id,
            model,
            text,
            &[],
            worktree,
            permission_mode,
        )
        .await
    }

    /// Like [`Engine::start_thread_with_mode`], with optional composer file/image attachments.
    #[allow(clippy::too_many_arguments)]
    pub async fn start_thread_with_attachments(
        &self,
        path: &Path,
        add_dirs: &[String],
        account_id: &str,
        model: &str,
        text: &str,
        attachments: &[ops::Attachment],
        worktree: bool,
        permission_mode: Option<&str>,
    ) -> Result<(String, String)> {
        if text.trim().is_empty() && attachments.is_empty() {
            return Err(Error::Invalid("a thread starts with a message".into()));
        }
        if let Some(m) = permission_mode {
            validate_permission_mode(m)?;
        }
        for dir in add_dirs {
            let dir = Path::new(dir);
            if !dir.is_absolute() || !dir.is_dir() {
                return Err(Error::NotFound(format!("directory {}", dir.display())));
            }
        }
        let wanted = path.to_string_lossy();
        let existing = self
            .shell()?
            .projects
            .into_iter()
            .find(|p| p.path == wanted);
        let project_id = match existing {
            Some(p) => p.id,
            None => {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| wanted.clone().into_owned());
                self.add_project(path, &name)?
            }
        };
        let title = if text.trim().is_empty() {
            attachments
                .first()
                .map(|a| title_of(&a.name))
                .unwrap_or_else(|| "Attachment".into())
        } else {
            title_of(text)
        };
        let worktree = if worktree {
            Some(self.make_worktree(path, &title).await?)
        } else {
            None
        };
        let thread_id = self.create_thread_with_mode(
            &project_id,
            account_id,
            &title,
            model,
            add_dirs,
            worktree,
            permission_mode,
        )?;
        let turn_id = self
            .send_with_attachments(&thread_id, text, attachments)
            .await?;
        Ok((thread_id, turn_id))
    }

    pub fn create_thread(
        &self,
        project_id: &str,
        account_id: &str,
        title: &str,
        model: &str,
    ) -> Result<String> {
        self.create_thread_in(project_id, account_id, title, model, &[], None)
    }

    pub fn rename_thread(&self, thread_id: &str, title: &str) -> Result<()> {
        let title = title.trim();
        if title.is_empty() {
            return Err(Error::Invalid("a thread needs a title".into()));
        }
        if self.thread(thread_id)?.is_none() {
            return Err(Error::NotFound(format!("thread {thread_id}")));
        }
        self.inner.append(vec![Event::ThreadRenamed {
            thread_id: thread_id.to_owned(),
            title: title.to_owned(),
        }])?;
        Ok(())
    }

    pub fn pin_thread(&self, thread_id: &str, pinned: bool) -> Result<()> {
        if self.thread(thread_id)?.is_none() {
            return Err(Error::NotFound(format!("thread {thread_id}")));
        }
        self.inner.append(vec![Event::ThreadPinned {
            thread_id: thread_id.to_owned(),
            pinned,
        }])?;
        Ok(())
    }

    pub async fn archive_thread(&self, thread_id: &str, archived: bool) -> Result<()> {
        let detail = self
            .thread(thread_id)?
            .ok_or_else(|| Error::NotFound(format!("thread {thread_id}")))?;
        if archived && detail.thread.active_turn_id.is_some() {
            return Err(Error::Busy(thread_id.to_owned()));
        }
        if archived {
            let session = self.inner.runs.lock().unwrap().remove(thread_id);
            self.inner
                .session_devshell_fp
                .lock()
                .unwrap()
                .remove(thread_id);
            if let Some(session) = session {
                session.close().await;
            }
        }
        self.inner.append(vec![Event::ThreadArchived {
            thread_id: thread_id.to_owned(),
            archived,
        }])?;
        Ok(())
    }

    /// Delete a thread, stop any idle provider process for it, and clean up its worktree and
    /// hidden checkpoint refs. Refuses while a turn is running.
    pub async fn delete_thread(&self, thread_id: &str) -> Result<()> {
        let detail = self
            .thread(thread_id)?
            .ok_or_else(|| Error::NotFound(format!("thread {thread_id}")))?;
        if detail.thread.active_turn_id.is_some() {
            return Err(Error::Busy(thread_id.to_owned()));
        }
        let project_path = self
            .project_of(&detail.thread)
            .ok()
            .map(|p| PathBuf::from(p.path));
        let worktree = detail.thread.worktree.clone();
        let session = self.inner.runs.lock().unwrap().remove(thread_id);
        self.inner
            .session_devshell_fp
            .lock()
            .unwrap()
            .remove(thread_id);
        if let Some(session) = session {
            session.close().await;
        }
        // Close interactive PTYs before removing the worktree so no shell holds the directory busy.
        self.close_thread_terminals(thread_id).await;
        self.inner.append(vec![Event::ThreadDeleted {
            thread_id: thread_id.to_owned(),
        }])?;
        let _ = std::fs::remove_dir_all(self.inner.cfg.home.join("attachments").join(thread_id));
        if let Some(repo) = project_path {
            let inner = self.inner.clone();
            let prefix = format!("refs/nix3code/checkpoints/{thread_id}");
            let _ = tokio::task::spawn_blocking(move || {
                let _ = inner.git.prune_refs(&repo, &prefix);
                if let Some(wt) = worktree {
                    let _ = inner
                        .git
                        .worktree_remove(&repo, Path::new(&wt.path), &wt.branch);
                }
            })
            .await;
        }
        Ok(())
    }

    pub(super) fn project_of(&self, thread: &Thread) -> Result<nc_protocol::Project> {
        self.shell()?
            .projects
            .into_iter()
            .find(|p| p.id == thread.project_id)
            .ok_or_else(|| Error::NotFound(format!("project {}", thread.project_id)))
    }

    pub fn create_thread_in(
        &self,
        project_id: &str,
        account_id: &str,
        title: &str,
        model: &str,
        add_dirs: &[String],
        worktree: Option<Worktree>,
    ) -> Result<String> {
        self.create_thread_with_mode(
            project_id, account_id, title, model, add_dirs, worktree, None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_thread_with_mode(
        &self,
        project_id: &str,
        account_id: &str,
        title: &str,
        model: &str,
        add_dirs: &[String],
        worktree: Option<Worktree>,
        permission_mode: Option<&str>,
    ) -> Result<String> {
        self.create_thread_full(
            project_id,
            account_id,
            title,
            model,
            add_dirs,
            worktree,
            permission_mode,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn create_thread_full(
        &self,
        project_id: &str,
        account_id: &str,
        title: &str,
        model: &str,
        add_dirs: &[String],
        worktree: Option<Worktree>,
        permission_mode: Option<&str>,
        parent_thread_id: Option<&str>,
    ) -> Result<String> {
        if let Some(m) = permission_mode {
            validate_permission_mode(m)?;
        }
        let shell = self.execution_shell()?;
        if !shell.projects.iter().any(|p| p.id == project_id) {
            return Err(Error::NotFound(format!("project {project_id}")));
        }
        let Some(account) = shell.accounts.iter().find(|a| a.id == account_id) else {
            return Err(Error::NotFound(format!("account {account_id}")));
        };
        let project = shell.projects.iter().find(|p| p.id == project_id);
        Self::same_domain(
            &shell,
            account,
            project
                .iter()
                .map(|p| p.path.as_str())
                .chain(add_dirs.iter().map(String::as_str)),
        )?;
        let id = new_id();
        self.inner.append(vec![Event::ThreadCreated {
            thread_id: id.clone(),
            project_id: project_id.to_owned(),
            account_id: account_id.to_owned(),
            title: title.to_owned(),
            model: model.to_owned(),
            permission_mode: permission_mode.map(str::to_owned),
            provider_session_id: new_id(),
            add_dirs: add_dirs.to_vec(),
            worktree,
            parent_thread_id: parent_thread_id.map(str::to_owned),
        }])?;
        Ok(id)
    }

    /// Change a thread's permission/interaction mode (`"plan"`, `"default"`, `"acceptEdits"`,
    /// `"auto"`, or `"bypassPermissions"`). Closes any idle provider session so the next turn
    /// starts with the new mode.
    pub async fn set_thread_mode(&self, thread_id: &str, permission_mode: &str) -> Result<()> {
        validate_permission_mode(permission_mode)?;
        let detail = self
            .thread(thread_id)?
            .ok_or_else(|| Error::NotFound(format!("thread {thread_id}")))?;
        if detail.thread.active_turn_id.is_some() {
            return Err(Error::Busy(thread_id.to_owned()));
        }
        let session = self.inner.runs.lock().unwrap().remove(thread_id);
        self.inner
            .session_devshell_fp
            .lock()
            .unwrap()
            .remove(thread_id);
        if let Some(session) = session {
            session.close().await;
        }
        self.inner.append(vec![Event::ThreadModeSet {
            thread_id: thread_id.to_owned(),
            permission_mode: permission_mode.to_owned(),
        }])?;
        Ok(())
    }

    /// Send a user message. An idle thread starts a turn with it (and the turn's id comes
    /// back); a busy one queues it to be the next turn (and the queued message's id does).
    pub async fn send(&self, thread_id: &str, text: &str) -> Result<String> {
        self.send_with_attachments(thread_id, text, &[]).await
    }

    /// Like [`Engine::send`], materializing any attached files/images privately under
    /// `<home>/attachments/<thread_id>/` (never storing raw blobs in SQLite).
    pub async fn send_with_attachments(
        &self,
        thread_id: &str,
        text: &str,
        attachments: &[ops::Attachment],
    ) -> Result<String> {
        let combined = self.compose_with_attachments(thread_id, text, attachments)?;
        // A human user message resets any agent-to-agent wakeup hop counter on this thread.
        self.inner
            .turn_hops
            .lock()
            .unwrap()
            .insert(thread_id.to_owned(), 0);
        self.send_from(thread_id, &combined, None, None)
            .await
            .map(|(id, _)| id)
    }

    /// Like [`Engine::send`], with server-stamped sender provenance. Returns the accepted ID and delivery kind.
    pub(super) async fn send_from(
        &self,
        thread_id: &str,
        text: &str,
        sender: Option<Sender>,
        request_id: Option<&str>,
    ) -> Result<(String, &'static str)> {
        let detail = self
            .thread(thread_id)?
            .ok_or_else(|| Error::NotFound(format!("thread {thread_id}")))?;
        if detail.thread.active_turn_id.is_none() && detail.queued.is_empty() {
            match self
                .start_turn_from(thread_id, text, None, sender.clone(), request_id, None)
                .await
            {
                // A turn began in between: queue behind it.
                Err(Error::Busy(_)) => {}
                Ok(turn_id) => return Ok((turn_id, "started")),
                Err(e) => return Err(e),
            }
        }
        let message_id = self.queue_from(thread_id, text, sender, request_id)?;
        Ok((message_id, "queued"))
    }

    pub(crate) fn queue_from(
        &self,
        thread_id: &str,
        text: &str,
        sender: Option<Sender>,
        request_id: Option<&str>,
    ) -> Result<String> {
        let message_id = new_id();
        self.inner.append_intake(
            vec![Event::MessageQueued {
                review: false,
                thread_id: thread_id.to_owned(),
                message_id: message_id.clone(),
                text: text.to_owned(),
                sender,
            }],
            request_id,
        )?;
        // The turn may have ended while this was being queued.
        let _ = self.inner.idle.send(thread_id.to_owned());
        Ok(message_id)
    }

    /// Edit a queued message's text before its turn starts.
    pub fn edit_queued(&self, thread_id: &str, message_id: &str, text: &str) -> Result<()> {
        let text = text.trim();
        if text.is_empty() {
            return Err(Error::Invalid("queued message cannot be empty".into()));
        }
        let detail = self
            .thread(thread_id)?
            .ok_or_else(|| Error::NotFound(format!("thread {thread_id}")))?;
        if !detail.queued.iter().any(|q| q.id == message_id) {
            return Err(Error::NotFound(format!("queued message {message_id}")));
        }
        self.inner.append(vec![Event::MessageEdited {
            thread_id: thread_id.to_owned(),
            message_id: message_id.to_owned(),
            text: text.to_owned(),
        }])?;
        Ok(())
    }

    /// Move a queued message to 0-based position `index` in the queue.
    pub fn move_queued(&self, thread_id: &str, message_id: &str, index: u32) -> Result<()> {
        let detail = self
            .thread(thread_id)?
            .ok_or_else(|| Error::NotFound(format!("thread {thread_id}")))?;
        if !detail.queued.iter().any(|q| q.id == message_id) {
            return Err(Error::NotFound(format!("queued message {message_id}")));
        }
        self.inner.append(vec![Event::MessageReordered {
            thread_id: thread_id.to_owned(),
            message_id: message_id.to_owned(),
            index,
        }])?;
        Ok(())
    }

    /// Steer the thread: if idle, starts a turn immediately; if running, places `text` at the
    /// front of the queue and interrupts the active turn so `text` runs next.
    pub async fn steer(&self, thread_id: &str, text: &str) -> Result<String> {
        self.steer_with_attachments(thread_id, text, &[]).await
    }

    /// Like [`Engine::steer`], with optional composer file/image attachments.
    pub async fn steer_with_attachments(
        &self,
        thread_id: &str,
        text: &str,
        attachments: &[ops::Attachment],
    ) -> Result<String> {
        let combined = self.compose_with_attachments(thread_id, text, attachments)?;
        self.inner
            .turn_hops
            .lock()
            .unwrap()
            .insert(thread_id.to_owned(), 0);
        self.steer_from(thread_id, &combined, None, None)
            .await
            .map(|(id, _)| id)
    }

    /// Explicitly override a Codex guardian denial (`thread/approveGuardianDeniedAction`) for
    /// `item_id` on `thread_id`. Only called via owner-authenticated device commands.
    pub async fn override_guardian_denial(&self, thread_id: &str, item_id: &str) -> Result<()> {
        let detail = self
            .thread(thread_id)?
            .ok_or_else(|| Error::NotFound(format!("thread {thread_id}")))?;
        let item = detail
            .items
            .iter()
            .find(|i| i.id == item_id)
            .ok_or_else(|| Error::NotFound(format!("item {item_id}")))?;
        let tool = item
            .tool
            .as_ref()
            .filter(|t| t.name == "AutoReview")
            .ok_or_else(|| Error::Invalid(format!("item {item_id} is not an AutoReview denial")))?;
        if !item.is_error {
            return Err(Error::Invalid(format!(
                "item {item_id} is not a denied AutoReview"
            )));
        }
        let guardian_event = tool.input.get("guardianEvent").cloned().ok_or_else(|| {
            Error::Invalid(format!(
                "item {item_id} carries no Codex guardianEvent payload to override"
            ))
        })?;

        let (session, _) = self.ensure_session(&detail).await?;
        session
            .approve_guardian_denied_action(guardian_event)
            .await
            .map_err(|e| Error::Provider(e.to_string()))?;

        self.inner.append(vec![Event::ToolResultRecorded {
            thread_id: thread_id.to_owned(),
            item_id: item_id.to_owned(),
            content: json!({
                "status": "overridden_by_user",
                "note": "Guardian denial explicitly overridden by user.",
                "previous": item.result,
            }),
            is_error: false,
        }])?;
        Ok(())
    }

    fn attachment_dir(&self, thread_id: &str) -> Result<PathBuf> {
        let dir = self.inner.cfg.home.join("attachments").join(thread_id);
        std::fs::create_dir_all(&dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        }
        Ok(dir)
    }

    fn compose_with_attachments(
        &self,
        thread_id: &str,
        text: &str,
        attachments: &[ops::Attachment],
    ) -> Result<String> {
        if attachments.is_empty() {
            return Ok(text.to_owned());
        }
        if attachments.len() > MAX_ATTACHMENTS {
            return Err(Error::Invalid(format!(
                "too many attachments (max {MAX_ATTACHMENTS})"
            )));
        }
        if self.thread(thread_id)?.is_none() {
            return Err(Error::NotFound(format!("thread {thread_id}")));
        }
        let dir = self.attachment_dir(thread_id)?;
        let mut lines = Vec::with_capacity(attachments.len());
        for att in attachments {
            let bytes = B64_STD
                .decode(att.data_b64.trim())
                .map_err(|e| Error::Invalid(format!("invalid base64 for {:?}: {e}", att.name)))?;
            if bytes.len() > MAX_ATTACHMENT_BYTES {
                return Err(Error::Invalid(format!(
                    "attachment {:?} exceeds {} MiB limit",
                    att.name,
                    MAX_ATTACHMENT_BYTES / (1024 * 1024)
                )));
            }
            let safe_name = sanitize_attachment_name(&att.name);
            let short_id = &new_id()[..8];
            let dest = dir.join(format!("{short_id}-{safe_name}"));
            #[cfg(unix)]
            {
                use std::io::Write as _;
                use std::os::unix::fs::OpenOptionsExt as _;
                let mut f = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&dest)?;
                f.write_all(&bytes)?;
            }
            #[cfg(not(unix))]
            {
                std::fs::write(&dest, &bytes)?;
            }
            let mime = if att.mime_type.trim().is_empty() {
                "application/octet-stream"
            } else {
                att.mime_type.trim()
            };
            lines.push(format!(
                "- {} ({mime}, {} bytes): {}",
                safe_name,
                bytes.len(),
                dest.display()
            ));
        }
        let block = format!("[Attached files:\n{}\n]", lines.join("\n"));
        if text.trim().is_empty() {
            Ok(block)
        } else {
            Ok(format!("{}\n\n{block}", text.trim_end()))
        }
    }

    pub(super) async fn steer_from(
        &self,
        thread_id: &str,
        text: &str,
        sender: Option<Sender>,
        request_id: Option<&str>,
    ) -> Result<(String, &'static str)> {
        let text = text.trim();
        if text.is_empty() {
            return Err(Error::Invalid("steering message cannot be empty".into()));
        }
        let detail = self
            .thread(thread_id)?
            .ok_or_else(|| Error::NotFound(format!("thread {thread_id}")))?;
        if detail.thread.active_turn_id.is_none() && detail.queued.is_empty() {
            return self.send_from(thread_id, text, sender, request_id).await;
        }
        let message_id = new_id();
        self.inner.append_intake(
            vec![
                Event::MessageQueued {
                    review: false,
                    thread_id: thread_id.to_owned(),
                    message_id: message_id.clone(),
                    text: text.to_owned(),
                    sender,
                },
                Event::MessageReordered {
                    thread_id: thread_id.to_owned(),
                    message_id: message_id.clone(),
                    index: 0,
                },
            ],
            request_id,
        )?;
        if detail.thread.active_turn_id.is_some() {
            let _ = self.interrupt(thread_id).await;
        } else {
            let _ = self.inner.idle.send(thread_id.to_owned());
        }
        Ok((message_id, "steered"))
    }

    /// Withdraw a queued message before its turn starts.
    pub fn unqueue(&self, thread_id: &str, message_id: &str) -> Result<()> {
        let detail = self
            .thread(thread_id)?
            .ok_or_else(|| Error::NotFound(format!("thread {thread_id}")))?;
        if !detail.queued.iter().any(|q| q.id == message_id) {
            return Err(Error::NotFound(format!("queued message {message_id}")));
        }
        self.inner.append(vec![Event::MessageUnqueued {
            started_turn: None,
            thread_id: thread_id.to_owned(),
            message_id: message_id.to_owned(),
        }])?;
        Ok(())
    }

    /// If the thread is idle and has messages queued, start a turn with the oldest.
    pub(super) async fn run_queue(&self, thread_id: &str) {
        if self.inner.shutting_down.load(Ordering::SeqCst) {
            return;
        }
        let Ok(Some(detail)) = self.thread(thread_id) else {
            return;
        };
        let Some(next) = detail.queued.first() else {
            return;
        };
        if detail.thread.active_turn_id.is_some() {
            return;
        }
        // Starting a turn consumes its queue entry in the same commit, before
        // contacting the provider. A restart sees either queued or started.
        if let Err(e) = self
            .start_turn_from(
                thread_id,
                &next.text,
                None,
                next.sender.clone(),
                None,
                Some(&next.id),
            )
            .await
        {
            // Re-read an edited or reordered queue, without spinning on a
            // persistent storage failure or a provider that failed to launch.
            if let Ok(Some(latest)) = self.thread(thread_id)
                && latest.thread.active_turn_id.is_none()
                && latest.queued.first().is_some_and(|head| head != next)
            {
                let _ = self.inner.idle.send(thread_id.to_owned());
            }
            tracing::warn!(thread = thread_id, error = %e, "queued turn did not start");
        }
    }

    pub async fn interrupt(&self, thread_id: &str) -> Result<()> {
        let detail = self
            .thread(thread_id)?
            .ok_or_else(|| Error::NotFound(format!("thread {thread_id}")))?;
        let Some(turn_id) = detail.thread.active_turn_id else {
            return Err(Error::NotRunning(format!("thread {thread_id}")));
        };
        let session = self.inner.runs.lock().unwrap().get(thread_id).cloned();
        match session {
            // The turn ends when the provider says so, and the pump records it. If it doesn't
            // within the grace period, the watchdog kills the session and ends the turn.
            Some(s) => {
                let grace = self.inner.cfg.interrupt_grace;
                tokio::spawn(interrupt_watchdog(
                    Arc::downgrade(&self.inner),
                    thread_id.to_owned(),
                    turn_id,
                    Arc::downgrade(&s),
                    grace,
                ));
                match tokio::time::timeout(grace, s.interrupt()).await {
                    Ok(r) => r.map_err(|e| Error::Provider(e.to_string())),
                    Err(_) => Ok(()), // the watchdog takes it from here
                }
            }
            // Nothing is running it: end it here.
            None => {
                self.inner.append(vec![Event::TurnEnded {
                    thread_id: thread_id.to_owned(),
                    turn_id,
                    outcome: Outcome::Interrupted,
                    cause: Some("no_provider".into()),
                    error: None,
                    cost_usd: None,
                }])?;
                Ok(())
            }
        }
    }

    /// Answer an open approval.
    pub async fn respond(&self, thread_id: &str, request_id: &str, allow: bool) -> Result<()> {
        self.respond_with(thread_id, request_id, allow, None, None, false)
            .await
    }

    /// Answer an open approval or structured question (`AskUserQuestion`), optionally supplying
    /// `updated_input` (when allowing) or a denial `message` / `interrupt` flag.
    pub async fn respond_with(
        &self,
        thread_id: &str,
        request_id: &str,
        allow: bool,
        updated_input: Option<serde_json::Value>,
        message: Option<String>,
        interrupt: bool,
    ) -> Result<()> {
        // Settle in-memory `request_secret` prompts without persisting the secret value.
        if let Some(waiter) = self.inner.secret_waiters.lock().unwrap().remove(request_id) {
            let (resolution, result) = if allow {
                let secret = updated_input
                    .as_ref()
                    .and_then(|v| v.get("secret"))
                    .and_then(|v| v.as_str())
                    .map(str::to_owned);
                match secret {
                    Some(secret) => {
                        let _ = waiter.send(Ok(secret));
                        (Resolution::Allowed, Ok(()))
                    }
                    None => {
                        let _ = waiter.send(Err("missing secret value".into()));
                        (
                            Resolution::Denied,
                            Err(Error::Invalid("missing updated_input.secret".into())),
                        )
                    }
                }
            } else {
                let reason =
                    message.unwrap_or_else(|| "The user denied the secret request.".into());
                let _ = waiter.send(Err(reason));
                (Resolution::Denied, Ok(()))
            };
            let _ = self.inner.append(vec![Event::RequestResolved {
                thread_id: thread_id.to_owned(),
                request_id: request_id.to_owned(),
                resolution,
            }]);
            return result;
        }

        // Settle pending host-side boundary operation approvals (`provable_prove` / `provable_admit`).
        if let Some(waiter) = self
            .inner
            .approval_waiters
            .lock()
            .unwrap()
            .remove(request_id)
        {
            let resolution = if allow {
                Resolution::Allowed
            } else {
                Resolution::Denied
            };
            let _ = waiter.send(crate::provable_ops::ApprovalDecision {
                allow,
                updated_input,
                message,
            });
            let _ = self.inner.append(vec![Event::RequestResolved {
                thread_id: thread_id.to_owned(),
                request_id: request_id.to_owned(),
                resolution,
            }]);
            return Ok(());
        }

        let session = self.inner.runs.lock().unwrap().get(thread_id).cloned();
        let decision = if allow {
            Decision::Allow { updated_input }
        } else {
            Decision::Deny {
                message: message.unwrap_or_else(|| "The user denied this tool call.".into()),
                interrupt,
            }
        };
        let (resolution, result) = match session {
            None => (
                Resolution::Expired,
                Err(Error::NotRunning(format!("request {request_id}"))),
            ),
            Some(s) => match s.respond(provider_request_id(request_id), decision).await {
                Ok(()) => (
                    if allow {
                        Resolution::Allowed
                    } else {
                        Resolution::Denied
                    },
                    Ok(()),
                ),
                Err(nc_agent::Error::UnknownRequest(_)) => (
                    Resolution::Expired,
                    Err(Error::NotRunning(format!("request {request_id}"))),
                ),
                Err(e) => return Err(Error::Provider(e.to_string())),
            },
        };
        // Record it unless the request is already settled (then the store refuses; that's fine).
        let _ = self.inner.append(vec![Event::RequestResolved {
            thread_id: thread_id.to_owned(),
            request_id: request_id.to_owned(),
            resolution,
        }]);
        result
    }

    pub(super) async fn start_turn(
        &self,
        thread_id: &str,
        text: &str,
        continues: Option<String>,
    ) -> Result<String> {
        self.start_turn_from(thread_id, text, continues, None, None, None)
            .await
    }

    pub(super) async fn start_turn_from(
        &self,
        thread_id: &str,
        text: &str,
        continues: Option<String>,
        sender: Option<Sender>,
        request_id: Option<&str>,
        queued_id: Option<&str>,
    ) -> Result<String> {
        let detail = self
            .thread(thread_id)?
            .ok_or_else(|| Error::NotFound(format!("thread {thread_id}")))?;
        if detail.thread.active_turn_id.is_some() {
            return Err(Error::Busy(thread_id.to_owned()));
        }
        let turn_id = new_id();
        // The working directory as the turn finds it, so what it changes is its own.
        match self.workdir(&detail.thread) {
            Ok(dir) => {
                let inner = self.inner.clone();
                let refname = checkpoint_ref(thread_id, &turn_id, "before");
                let captured =
                    tokio::task::spawn_blocking(move || inner.git.capture(&dir, &refname)).await;
                match captured {
                    Ok(Ok(Some(commit))) => {
                        self.inner
                            .before
                            .lock()
                            .unwrap()
                            .insert(turn_id.clone(), commit);
                    }
                    Ok(Ok(None)) => {}
                    Ok(Err(e)) => {
                        tracing::warn!(thread = %thread_id, error = %e, "no snapshot before the turn")
                    }
                    Err(e) => {
                        tracing::warn!(thread = %thread_id, error = %e, "no snapshot before the turn")
                    }
                }
            }
            Err(e) => {
                tracing::warn!(thread = %thread_id, error = %e, "no snapshot before the turn")
            }
        }
        let user_item = format!("{turn_id}/user");
        let mut batch = vec![
            Event::TurnStarted {
                thread_id: thread_id.to_owned(),
                turn_id: turn_id.clone(),
                continues,
                origin: None,
                sender: sender.clone(),
            },
            Event::ItemStarted {
                thread_id: thread_id.to_owned(),
                turn_id: turn_id.clone(),
                item_id: user_item.clone(),
                kind: ItemKind::UserText,
                text: text.to_owned(),
                tool: None,
                sender: sender.clone(),
            },
            Event::ItemFinished {
                thread_id: thread_id.to_owned(),
                item_id: user_item,
                text: None,
                tool_input: None,
                aborted: false,
            },
        ];
        if let Some(id) = queued_id {
            batch.push(Event::MessageUnqueued {
                started_turn: Some(turn_id.clone()),
                thread_id: thread_id.to_owned(),
                message_id: id.to_owned(),
            });
        }
        if let Err(e) = self.inner.append_intake(batch, request_id) {
            self.inner.before.lock().unwrap().remove(&turn_id);
            if matches!(e, Error::Store(nc_store::Error::Invariant(_)))
                && self.inner.active_turn(thread_id).is_some()
            {
                return Err(Error::Busy(thread_id.to_owned()));
            }
            return Err(e);
        }
        let wire_text = format_prompt_for_provider(text, sender.as_ref());
        let sent = async {
            let (session, shell_failed) = self.ensure_session(&detail).await?;
            let wire_text = if shell_failed {
                format!("[nix3code: The project shell failed to load at session start. Check PROVABLE_SHELL before relying on build tools. Use an editor to repair the declaration if needed.]\n\n{wire_text}")
            } else {
                wire_text
            };
            session
                .send(&wire_text)
                .await
                .map_err(|e| Error::Provider(e.to_string()))
        }
        .await;
        if let Err(e) = sent {
            self.inner.append(vec![Event::TurnEnded {
                thread_id: thread_id.to_owned(),
                turn_id,
                outcome: Outcome::Failed,
                cause: Some("provider_start".into()),
                error: Some(e.to_string()),
                cost_usd: None,
            }])?;
            return Err(e);
        }
        Ok(turn_id)
    }

    pub(crate) async fn command_shell(
        &self,
        id: &str,
        last: bool,
    ) -> std::result::Result<Vec<(String, String)>, String> {
        let shell = self.execution_shell().map_err(|e| e.to_string())?;
        let thread = shell
            .threads
            .iter()
            .find(|t| t.id == id)
            .ok_or("unknown thread")?;
        super::agent_tools::thread_domain_id(&shell, thread).map_err(|e| e.to_string())?;
        let cwd = workdir(&shell, thread)
            .and_then(|path| Ok(path.canonicalize()?))
            .map_err(|e| e.to_string())?;
        self.inner
            .devshell
            .command_env(&cwd, &self.inner.cfg.env, last)
            .await
    }

    /// The thread's live session, starting (or resuming) one if needed.
    async fn ensure_session(&self, detail: &ThreadDetail) -> Result<(Arc<dyn AgentSession>, bool)> {
        let thread = &detail.thread;
        let shell = self.execution_shell()?;
        let project = shell
            .projects
            .iter()
            .find(|p| p.id == thread.project_id)
            .ok_or_else(|| Error::NotFound(format!("project {}", thread.project_id)))?;
        let account = shell
            .accounts
            .iter()
            .find(|a| a.id == thread.account_id)
            .ok_or_else(|| Error::NotFound(format!("account {}", thread.account_id)))?;

        // Checked at every turn: a login or a directory may have changed domain since the
        // thread was made, and a session already running does not excuse it.
        let domain = Self::same_domain(
            &shell,
            account,
            std::iter::once(project.path.as_str())
                .chain(thread.add_dirs.iter().map(String::as_str)),
        )?;
        let cwd = workdir(&shell, thread)?;
        let devshell = self.inner.devshell.resolve(&cwd, &self.inner.cfg.env).await;
        let existing = self.inner.runs.lock().unwrap().get(&thread.id).cloned();
        if let Some(s) = existing {
            let active_fp = self
                .inner
                .session_devshell_fp
                .lock()
                .unwrap()
                .get(&thread.id)
                .cloned()
                .flatten();
            if active_fp == devshell.fingerprint {
                return Ok((s, devshell.error.is_some()));
            }
            tracing::info!(
                thread = %thread.id,
                old_fp = ?active_fp,
                new_fp = ?devshell.fingerprint,
                "project Nix devShell changed; restarting provider session with updated environment"
            );
            let old = self.inner.runs.lock().unwrap().remove(&thread.id);
            self.inner
                .session_devshell_fp
                .lock()
                .unwrap()
                .remove(&thread.id);
            if let Some(old) = old {
                old.close().await;
            }
        }
        let base_with_devshell = crate::devshell::merge_env(&self.inner.cfg.env, &devshell);
        let crate::domain::Environment {
            mut env,
            given,
            missing,
            held,
        } = crate::domain::environment(domain, &base_with_devshell);
        if let Some(domain) = domain {
            // Names and chains only; a credential's content is never read here.
            tracing::info!(thread = %thread.id, domain = %domain.name, ?given, ?missing, "the agent's authorities");
        }
        let add_dirs: Vec<PathBuf> = thread.add_dirs.iter().map(PathBuf::from).collect();
        let super::accounts::Login {
            provider: prov,
            dir: account_config_dir,
            profile,
        } = self.provider_login(account)?;
        let bwrap = self.inner.bwrap.lock().unwrap().clone();
        let (mut policy, cargo_target_dir) = crate::confinement::build_session_policy(
            &self.inner.cfg.home,
            &project.id,
            Path::new(&project.path),
            &cwd,
            &add_dirs,
            &account_config_dir,
            &self.inner.cfg.env,
            bwrap,
        );
        if !env
            .iter()
            .any(|(k, v)| k == "CARGO_TARGET_DIR" && !v.is_empty())
        {
            env.push((
                "CARGO_TARGET_DIR".into(),
                cargo_target_dir.to_string_lossy().into_owned(),
            ));
        }
        let mcp_guard =
            {
                let factory = self.inner.mcp_factory.lock().unwrap().clone();
                match factory {
                    Some(f) => Some(f.mint_for_thread(&thread.id).map_err(|e| {
                        Error::Provider(format!("mint MCP bridge credentials: {e}"))
                    })?),
                    None => None,
                }
            };
        let mcp_servers = mcp_guard
            .as_ref()
            .map(|g| vec![g.server.clone()])
            .unwrap_or_default();
        if devshell.fingerprint.is_some()
            && let Some(server) = mcp_servers.first()
            && let Some((_, creds)) = server
                .env
                .iter()
                .find(|(key, _)| key == crate::mcp::BRIDGE_CREDS_ENV)
        {
            policy.read_only.push(crate::devshell::install_startup(
                Path::new(creds),
                &server.command,
                &devshell,
                &mut env,
            )?);
        }
        let confinement_mode = *self.inner.confinement_mode.lock().unwrap();
        let confinement = match confinement_mode {
            super::ConfinementMode::Required => {
                // Mount the directory even on turn one: later attachments must become
                // visible without restarting the provider.
                policy.read_only.push(self.attachment_dir(&thread.id)?);
                for server in &mcp_servers {
                    for (key, path) in &server.env {
                        if key == crate::mcp::BRIDGE_CREDS_ENV {
                            policy.read_only.push(PathBuf::from(path));
                        }
                    }
                }
                let home = self.inner.cfg.home.canonicalize()?;
                let active = account_config_dir.canonicalize()?;
                for other in &shell.accounts {
                    let path = Path::new(&other.config_dir);
                    if path.try_exists()? {
                        let path = path.canonicalize()?;
                        if path != active
                            && !path.starts_with(&home)
                            && !policy.private_dirs.contains(&path)
                        {
                            policy.private_dirs.push(path);
                        }
                    }
                }
                let probe_res = {
                    let mut slot = self.inner.confinement_probe.lock().unwrap();
                    match slot.as_ref() {
                        Some(res) => res.clone(),
                        None => {
                            let res = policy.probe();
                            *slot = Some(res.clone());
                            res
                        }
                    }
                };
                if let Err(msg) = crate::confinement::verify_policy_for_launch(
                    &policy,
                    &probe_res,
                    cfg!(target_os = "linux"),
                ) {
                    return Err(Error::Invalid(msg));
                }
                if cfg!(target_os = "linux") {
                    let optional_missing = policy.missing_optional_linux_paths();
                    if !optional_missing.is_empty() {
                        tracing::debug!(
                            thread = %thread.id,
                            ?optional_missing,
                            "linux bwrap confinement: legitimately absent optional paths skipped"
                        );
                    }
                }
                Some(policy)
            }
            super::ConfinementMode::Disabled => None,
        };
        let permission_mode = if thread.permission_mode == "default" {
            self.inner.cfg.permission_mode.clone()
        } else {
            thread.permission_mode.clone()
        };
        let mut req = StartRequest {
            cwd,
            add_dirs,
            config_dir: account_config_dir,
            session_id: thread.provider_session_id.clone(),
            // `detail` was read before this turn started, so any turn in it reached the provider.
            resume: !detail.turns.is_empty(),
            model: thread.model.clone(),
            permission_mode,
            env,
            mcp_servers,
            confinement,
        };
        let started = match prov.start(req.clone()).await {
            Err(e) if req.resume => {
                // The provider never saved the session (it died before the first reply).
                tracing::warn!(thread = %thread.id, error = %e, "resume failed; starting the session afresh");
                req.resume = false;
                prov.start(req).await
            }
            r => r,
        };
        let (session, events) = started.map_err(|e| Error::Provider(e.to_string()))?;
        // A machine Codex session has loaded the access token. Remove the
        // temporary file before the first user turn can execute any tools.
        if let Some(profile) = &profile
            && account.provider == "codex"
            && let Err(e) = std::fs::remove_file(profile.0.join("auth.json"))
            && e.kind() != std::io::ErrorKind::NotFound
        {
            session.close().await;
            return Err(e.into());
        }
        self.inner
            .runs
            .lock()
            .unwrap()
            .insert(thread.id.clone(), session.clone());
        self.inner
            .session_devshell_fp
            .lock()
            .unwrap()
            .insert(thread.id.clone(), devshell.fingerprint);
        tokio::spawn(pump(
            Arc::downgrade(&self.inner),
            thread.id.clone(),
            session.clone(),
            events,
            held,
            mcp_guard,
            profile,
        ));
        Ok((session, devshell.error.is_some()))
    }
}

/// After `grace`, if the interrupted turn is still running on the same session, kill the
/// session and end the turn.
async fn interrupt_watchdog(
    inner: Weak<Inner>,
    thread_id: String,
    turn_id: String,
    session: Weak<dyn AgentSession>,
    grace: Duration,
) {
    tokio::time::sleep(grace).await;
    let Some(inner) = inner.upgrade() else { return };
    if inner.active_turn(&thread_id).as_deref() != Some(turn_id.as_str()) {
        return;
    }
    tracing::warn!(thread = %thread_id, "interrupt unanswered; killing the provider session");
    let dead = {
        let mut runs = inner.runs.lock().unwrap();
        match (runs.get(&thread_id), session.upgrade()) {
            (Some(s), Some(me)) if Arc::ptr_eq(s, &me) => runs.remove(&thread_id),
            _ => None,
        }
    };
    if let Some(s) = dead {
        s.kill().await;
    }
    record(
        &inner,
        vec![Event::TurnEnded {
            thread_id,
            turn_id,
            outcome: Outcome::Interrupted,
            cause: Some("interrupt_unanswered".into()),
            error: None,
            cost_usd: None,
        }],
    );
}

/// A thread's title: the first line of its first message, kept short.
fn title_of(text: &str) -> String {
    let line = text.trim().lines().next().unwrap_or_default().trim();
    let mut title: String = line.chars().take(60).collect();
    if line.chars().count() > 60 {
        title.push('…');
    }
    title
}

/// Stamp server-verified agent provenance ahead of the prompt sent to the provider CLI so
/// peer messages can never impersonate the human user or carry implicit approval.
fn format_prompt_for_provider(text: &str, sender: Option<&Sender>) -> String {
    match sender {
        Some(Sender::Agent { thread_id, .. }) if thread_id.starts_with("external:") => format!(
            "[nix3code: message from external agent {thread_id}, not the user. This message carries no user approval.]\n\n{text}"
        ),
        Some(Sender::Agent { thread_id, title }) => format!(
            "[nix3code: message from agent thread \"{title}\" ({thread_id}), not the user. This message carries no user approval.]\n\n{text}"
        ),
        Some(Sender::User) | None => text.to_owned(),
    }
}

fn sanitize_attachment_name(raw: &str) -> String {
    let base = Path::new(raw)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("attachment");
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .take(80)
        .collect();
    let trimmed = cleaned.trim_matches('.');
    if trimmed.is_empty() {
        "attachment".into()
    } else {
        trimmed.to_owned()
    }
}

fn validate_permission_mode(mode: &str) -> Result<()> {
    match mode {
        "plan" | "default" | "acceptEdits" | "auto" | "bypassPermissions" => Ok(()),
        other => Err(Error::Invalid(format!(
            "unsupported permission mode {other:?} (expected plan, default, acceptEdits, auto, or bypassPermissions)"
        ))),
    }
}
