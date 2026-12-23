//! Worktree creation, turn checkpoint capture, diff computation, and rollback with recovery
//! snapshots.

use std::path::{Path, PathBuf};

use nc_protocol::{Checkpoint, Event, Shell, Thread, Worktree, wire::ops};

use super::{Engine, Error, Inner, Result};

impl Engine {
    /// A worktree for a new thread, on a branch named from its title, from what the
    /// repository holding `dir` has checked out. Its `path` is `dir`'s place in it.
    pub(super) async fn make_worktree(&self, dir: &Path, title: &str) -> Result<Worktree> {
        let inner = self.inner.clone();
        let dir = dir.to_owned();
        let title = title.to_owned();
        tokio::task::spawn_blocking(move || {
            let git = &inner.git;
            let top = git.toplevel(&dir).ok_or_else(|| {
                Error::Invalid(format!("{} is in no git repository", dir.display()))
            })?;
            let inside = dir.strip_prefix(&top).unwrap_or(Path::new("")).to_owned();
            let repo = top
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "repository".into());
            let name = format!(
                "{}-{}",
                crate::git::slug(&title),
                &uuid::Uuid::new_v4().simple().to_string()[..6]
            );
            let root = inner.cfg.home.join("worktrees").join(&repo).join(&name);
            let branch = format!("nix3code/{name}");
            let base = git
                .worktree_add(&top, &root, &branch)
                .map_err(|e| Error::Invalid(e.to_string()))?;
            // `dir`'s place in the worktree; joining an empty path would add a `/`.
            let path = if inside.as_os_str().is_empty() {
                root
            } else {
                root.join(inside)
            };
            Ok(Worktree {
                path: path.to_string_lossy().into_owned(),
                branch,
                base,
            })
        })
        .await
        .map_err(|e| Error::Invalid(e.to_string()))?
    }

    /// Where a thread's agent works: its worktree, or the project's directory.
    pub(super) fn workdir(&self, thread: &Thread) -> Result<PathBuf> {
        workdir(&self.shell()?, thread)
    }

    /// What a turn changed, with each file's patch.
    pub async fn turn_diff(&self, thread_id: &str, turn_id: &str) -> Result<ops::TurnDiff> {
        let detail = self
            .thread(thread_id)?
            .ok_or_else(|| Error::NotFound(format!("thread {thread_id}")))?;
        let turn = detail
            .turns
            .iter()
            .find(|t| t.id == turn_id)
            .ok_or_else(|| Error::NotFound(format!("turn {turn_id}")))?;
        let Some(Checkpoint {
            before: Some(before),
            after,
            ..
        }) = turn.checkpoint.clone()
        else {
            return Ok(ops::TurnDiff { files: vec![] });
        };
        // The project's checkout holds every snapshot, a worktree's too, and outlives it.
        let dir = PathBuf::from(&self.project_of(&detail.thread)?.path);
        let inner = self.inner.clone();
        let files = tokio::task::spawn_blocking(move || inner.git.diff(&dir, &before, &after))
            .await
            .map_err(|e| Error::Invalid(e.to_string()))?
            .map_err(|e| Error::Invalid(e.to_string()))?;
        Ok(ops::TurnDiff {
            files: files
                .into_iter()
                .map(|f| ops::FileDiff {
                    change: f.change,
                    patch: f.patch,
                })
                .collect(),
        })
    }

    /// Restore the thread's working directory to a turn's checkpoint commit (`before` if
    /// `to_before` is true, `after` otherwise). Refuses while a turn is running.
    pub async fn rollback_turn(
        &self,
        thread_id: &str,
        turn_id: &str,
        to_before: bool,
    ) -> Result<()> {
        let detail = self
            .thread(thread_id)?
            .ok_or_else(|| Error::NotFound(format!("thread {thread_id}")))?;
        if detail.thread.active_turn_id.is_some() {
            return Err(Error::Busy(thread_id.to_owned()));
        }
        let turn = detail
            .turns
            .iter()
            .find(|t| t.id == turn_id)
            .ok_or_else(|| Error::NotFound(format!("turn {turn_id}")))?;
        let checkpoint = turn
            .checkpoint
            .as_ref()
            .ok_or_else(|| Error::Invalid("this turn has no checkpoint to restore".into()))?;
        let commit = if to_before {
            checkpoint
                .before
                .clone()
                .ok_or_else(|| Error::Invalid("this turn has no pre-turn snapshot".into()))?
        } else {
            checkpoint.after.clone()
        };
        let dir = self.workdir(&detail.thread)?;
        let inner = self.inner.clone();
        let restore_commit = commit.clone();
        // Keep a separate recovery point for every attempt, including partial restores.
        let recovery = checkpoint_ref(
            thread_id,
            turn_id,
            &format!("pre-rollback/{}", uuid::Uuid::new_v4()),
        );
        tokio::task::spawn_blocking(move || {
            inner.git.capture(&dir, &recovery)?.ok_or_else(|| {
                crate::git::Error("could not snapshot checkout before rollback".into())
            })?;
            tracing::info!(%recovery, "saved checkout before rollback");
            inner.git.restore(&dir, &restore_commit)
        })
        .await
        .map_err(|e| Error::Invalid(e.to_string()))?
        .map_err(|e| Error::Invalid(e.to_string()))?;
        self.inner.append(vec![Event::TurnRolledBack {
            thread_id: thread_id.to_owned(),
            target_turn_id: turn_id.to_owned(),
            commit,
            to_before,
        }])?;
        Ok(())
    }
}

/// Where a thread's agent works: its worktree, or the project's directory.
pub(crate) fn workdir(shell: &Shell, thread: &Thread) -> Result<PathBuf> {
    if let Some(w) = &thread.worktree {
        return Ok(PathBuf::from(&w.path));
    }
    shell
        .projects
        .iter()
        .find(|p| p.id == thread.project_id)
        .map(|p| PathBuf::from(&p.path))
        .ok_or_else(|| Error::NotFound(format!("project {}", thread.project_id)))
}

/// The hidden ref that keeps one of a turn's snapshots: `before` or `after`.
pub(super) fn checkpoint_ref(thread_id: &str, turn_id: &str, when: &str) -> String {
    format!("refs/nix3code/checkpoints/{thread_id}/{turn_id}/{when}")
}

/// Snapshot an ended turn's working directory and record what the turn changed. A directory
/// in no git repository has nothing to record.
pub(super) fn checkpoint_after(inner: &Inner, thread_id: &str, turn_id: &str) {
    let found = (|| -> Result<_> {
        let store = inner.store.lock().unwrap();
        let shell = store.shell()?;
        let detail = store
            .thread(thread_id)?
            .ok_or_else(|| Error::NotFound(format!("thread {thread_id}")))?;
        Ok((workdir(&shell, &detail.thread)?, detail))
    })();
    let (dir, detail) = match found {
        Ok(f) => f,
        Err(e) => {
            tracing::warn!(thread = %thread_id, error = %e, "no snapshot after the turn");
            return;
        }
    };
    let before = inner.before.lock().unwrap().remove(turn_id).or_else(|| {
        // Its start was not snapshotted (a restart since, or the agent started it): what
        // the turn before it left stands in.
        let at = detail.turns.iter().position(|t| t.id == turn_id)?;
        detail.turns[..at]
            .iter()
            .rev()
            .find_map(|t| t.checkpoint.as_ref().map(|c| c.after.clone()))
    });
    let recorded = (|| -> std::result::Result<Option<Checkpoint>, String> {
        let refname = checkpoint_ref(thread_id, turn_id, "after");
        let Some(after) = inner
            .git
            .capture(&dir, &refname)
            .map_err(|e| e.to_string())?
        else {
            return Ok(None);
        };
        let files = match &before {
            Some(b) => inner
                .git
                .changes(&dir, b, &after)
                .map_err(|e| e.to_string())?,
            None => vec![],
        };
        Ok(Some(Checkpoint {
            before,
            after,
            files,
        }))
    })();
    match recorded {
        Ok(Some(checkpoint)) => {
            if let Err(e) = inner.append(vec![Event::TurnCheckpointed {
                thread_id: thread_id.to_owned(),
                turn_id: turn_id.to_owned(),
                checkpoint,
            }]) {
                tracing::warn!(thread = %thread_id, error = %e, "could not record the snapshot");
            }
        }
        Ok(None) => {}
        Err(e) => tracing::warn!(thread = %thread_id, error = %e, "no snapshot after the turn"),
    }
}
