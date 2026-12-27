//! Provider session startup, Nix devShell change detection, mid-turn command shell refresh,
//! and OS process confinement policy assembly.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use nc_agent::{AgentSession, StartRequest};
use nc_protocol::ThreadDetail;

use super::super::checkpoints::workdir;
use super::super::pump::pump;
use super::super::{ConfinementMode, Engine, Error, LiveRun, Result};

impl Engine {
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
        super::super::agent_tools::thread_domain_id(&shell, thread).map_err(|e| e.to_string())?;
        let cwd = workdir(&shell, thread)
            .and_then(|path| Ok(path.canonicalize()?))
            .map_err(|e| e.to_string())?;
        self.inner
            .devshell
            .command_env(&cwd, &self.inner.cfg.env, last)
            .await
    }

    /// The thread's live session, starting (or resuming) one if needed.
    /// When `expected_domain` is `Some(pin)`, verifies against the exact same execution shell
    /// snapshot used to select provider authorities that the thread still belongs to `pin`
    /// (preventing a concurrent domain reassignment after turn intake from launching a scheduled
    /// prompt under the new domain).
    pub(in crate::engine) async fn ensure_session(
        &self,
        detail: &ThreadDetail,
        expected_domain: Option<Option<&str>>,
    ) -> Result<(Arc<dyn AgentSession>, bool)> {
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
        if let Some(expected) = expected_domain
            && domain.map(|d| d.id.as_str()) != expected
        {
            return Err(Error::Invalid(
                "scheduled turn refused: thread authorization domain changed before session startup"
                    .into(),
            ));
        }
        let current_domain_id = domain.map(|d| d.id.clone());
        let cwd = workdir(&shell, thread)?;
        let devshell = self.inner.devshell.resolve(&cwd, &self.inner.cfg.env).await;
        let existing = self
            .inner
            .runs
            .lock()
            .unwrap()
            .get(&thread.id)
            .map(|r| (r.session.clone(), r.domain_id.clone()));
        if let Some((s, session_domain_id)) = existing {
            let active_fp = self
                .inner
                .session_devshell_fp
                .lock()
                .unwrap()
                .get(&thread.id)
                .cloned()
                .flatten();
            let reusable = if session_domain_id != current_domain_id {
                tracing::info!(
                    thread = %thread.id,
                    old_domain = ?session_domain_id,
                    new_domain = ?current_domain_id,
                    "thread authorization domain changed; restarting provider session with updated authorities"
                );
                false
            } else if active_fp == devshell.fingerprint {
                // Clone out of the map before invoking `renew()` so the `session_mcp_renew`
                // lock is never held while renewal queries `store`.
                let renew = self
                    .inner
                    .session_mcp_renew
                    .lock()
                    .unwrap()
                    .get(&thread.id)
                    .cloned();
                match renew {
                    Some(renew) => match renew() {
                        Ok(()) => true,
                        Err(e) => {
                            tracing::info!(
                                thread = %thread.id,
                                error = %e,
                                "MCP bridge credentials could not be renewed; restarting provider session"
                            );
                            false
                        }
                    },
                    None => true,
                }
            } else {
                tracing::info!(
                    thread = %thread.id,
                    old_fp = ?active_fp,
                    new_fp = ?devshell.fingerprint,
                    "project Nix devShell changed; restarting provider session with updated environment"
                );
                false
            };
            if reusable {
                return Ok((s, devshell.error.is_some()));
            }
            // Never retire or replace a live session while it still owns an active turn.
            let old = {
                let mut runs = self.inner.runs.lock().unwrap();
                if runs.get(&thread.id).is_some_and(|r| r.turn_id.is_some()) {
                    return Err(Error::Busy(thread.id.clone()));
                }
                runs.remove(&thread.id).map(|r| r.session)
            };
            self.inner
                .session_devshell_fp
                .lock()
                .unwrap()
                .remove(&thread.id);
            self.inner
                .session_mcp_renew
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
        let prov = self.inner.provider(&account.provider)?;
        let account_config_dir = self.profile_dir(&account.id)?;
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
        let expected_domain = domain.map(|d| d.id.as_str());
        let mcp_guard =
            {
                let factory = self.inner.mcp_factory.lock().unwrap().clone();
                match factory {
                    Some(f) => Some(f.mint_for_thread(&thread.id, expected_domain).map_err(
                        |e| Error::Provider(format!("mint MCP bridge credentials: {e}")),
                    )?),
                    None => None,
                }
            };
        let mcp_renew = mcp_guard.as_ref().and_then(|g| g.renew_handle());
        let mcp_servers = mcp_guard
            .as_ref()
            .map(|g| vec![g.server.clone()])
            .unwrap_or_default();
        let startup_dir = if devshell.fingerprint.is_some()
            && let Some(server) = mcp_servers.first()
            && let Some((_, creds)) = server
                .env
                .iter()
                .find(|(key, _)| key == crate::mcp::BRIDGE_CREDS_ENV)
        {
            Some(crate::devshell::install_startup(
                Path::new(creds),
                &server.command,
                &devshell,
                &mut env,
            )?)
        } else {
            None
        };
        let confinement_mode = *self.inner.confinement_mode.lock().unwrap();
        let confinement = match confinement_mode {
            ConfinementMode::Required => {
                // Mount the directory even on turn one: later attachments must become
                // visible without restarting the provider.
                policy.read_only.push(self.attachment_dir(&thread.id)?);
                for server in &mcp_servers {
                    for (key, path) in &server.env {
                        if key == crate::mcp::BRIDGE_CREDS_ENV {
                            // Expose the per-run directory (when credentials live in
                            // `<home>/mcp-runs/<run-id>/creds.json`) so atomic renames during
                            // token rotation are immediately visible across Linux bwrap bind
                            // mounts and macOS Seatbelt without exposing sibling runs.
                            let p = PathBuf::from(path);
                            let expose = match p.parent() {
                                Some(run_dir)
                                    if run_dir
                                        .parent()
                                        .and_then(|g| g.file_name())
                                        .is_some_and(|n| n == "mcp-runs") =>
                                {
                                    run_dir.to_path_buf()
                                }
                                _ => p,
                            };
                            policy.read_only.push(expose);
                        }
                    }
                }
                if let Some(dir) = startup_dir
                    && !policy
                        .read_only
                        .iter()
                        .any(|exposed| dir.starts_with(exposed))
                {
                    policy.read_only.push(dir);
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
            ConfinementMode::Disabled => None,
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
        let inserted = {
            let mut runs = self.inner.runs.lock().unwrap();
            if self
                .inner
                .shutting_down
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                false
            } else {
                runs.insert(
                    thread.id.clone(),
                    LiveRun {
                        session: session.clone(),
                        turn_id: None,
                        domain_id: current_domain_id,
                    },
                );
                true
            }
        };
        if !inserted {
            session.close().await;
            return Err(Error::NotRunning("server is shutting down".into()));
        }
        self.inner
            .session_devshell_fp
            .lock()
            .unwrap()
            .insert(thread.id.clone(), devshell.fingerprint);
        if let Some(renew) = mcp_renew {
            self.inner
                .session_mcp_renew
                .lock()
                .unwrap()
                .insert(thread.id.clone(), renew);
        } else {
            self.inner
                .session_mcp_renew
                .lock()
                .unwrap()
                .remove(&thread.id);
        }
        tokio::spawn(pump(
            Arc::downgrade(&self.inner),
            thread.id.clone(),
            session.clone(),
            events,
            held,
            mcp_guard,
        ));
        Ok((session, devshell.error.is_some()))
    }
}
