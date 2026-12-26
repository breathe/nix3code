//! Thread lifecycle CRUD, permission modes, composer attachments, turn execution (`turns`),
//! and provider session startup (`session`).

mod session;
mod turns;

use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64_STD;
use nc_protocol::wire::ops;
use nc_protocol::{Event, Thread, Worktree};

/// Maximum attachments accepted on a single composer message.
const MAX_ATTACHMENTS: usize = 8;
/// Maximum decoded size of a single composer attachment (10 MiB).
const MAX_ATTACHMENT_BYTES: usize = 10 * 1024 * 1024;

use super::{Engine, Error, Result, new_id};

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
        let op_lock = self.inner.thread_op_lock(thread_id);
        let _op_guard = op_lock.lock().await;
        let detail = self
            .thread(thread_id)?
            .ok_or_else(|| Error::NotFound(format!("thread {thread_id}")))?;
        if archived && detail.thread.active_turn_id.is_some() {
            return Err(Error::Busy(thread_id.to_owned()));
        }
        if archived {
            let session = self
                .inner
                .runs
                .lock()
                .unwrap()
                .remove(thread_id)
                .map(|r| r.session);
            self.inner
                .session_devshell_fp
                .lock()
                .unwrap()
                .remove(thread_id);
            self.inner
                .session_mcp_renew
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
        let op_lock = self.inner.thread_op_lock(thread_id);
        let _op_guard = op_lock.lock().await;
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
        let session = self
            .inner
            .runs
            .lock()
            .unwrap()
            .remove(thread_id)
            .map(|r| r.session);
        self.inner
            .session_devshell_fp
            .lock()
            .unwrap()
            .remove(thread_id);
        self.inner
            .session_mcp_renew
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
        self.inner.thread_ops.lock().unwrap().remove(thread_id);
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
        let op_lock = self.inner.thread_op_lock(thread_id);
        let _op_guard = op_lock.lock().await;
        let detail = self
            .thread(thread_id)?
            .ok_or_else(|| Error::NotFound(format!("thread {thread_id}")))?;
        if detail.thread.active_turn_id.is_some() {
            return Err(Error::Busy(thread_id.to_owned()));
        }
        let session = self
            .inner
            .runs
            .lock()
            .unwrap()
            .remove(thread_id)
            .map(|r| r.session);
        self.inner
            .session_devshell_fp
            .lock()
            .unwrap()
            .remove(thread_id);
        self.inner
            .session_mcp_renew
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
