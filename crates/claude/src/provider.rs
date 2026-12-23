//! `nc_agent::Provider` implementation for Claude Code.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use nc_agent::{
    AgentSession, AuthStatus, BoxFuture, Error, LoginHandle, ModelInfo, Provider, Result,
    StartRequest, StartedSession,
};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

use crate::{Session, SpawnConfig, Start, auth, catalog, child_env};

const AUTH_TIMEOUT: Duration = Duration::from_secs(30);

/// Drives the pinned `claude` CLI as a [`Provider`].
pub struct ClaudeProvider {
    /// Absolute path to the pinned `claude` binary.
    claude: PathBuf,
    /// Directory containing no-op `open`/`xdg-open` shims for headless `claude auth login`.
    shims_dir: PathBuf,
}

impl ClaudeProvider {
    pub fn new(claude: PathBuf, shims_dir: PathBuf) -> Self {
        Self { claude, shims_dir }
    }

    fn auth_command(&self, config_dir: &Path, env: &[(String, String)], args: &[&str]) -> Command {
        let mut cmd = Command::new(&self.claude);
        cmd.arg("auth").args(args).env_clear();
        for (k, v) in child_env(env) {
            if k == "PATH" {
                cmd.env("PATH", format!("{}:{v}", self.shims_dir.display()));
            } else {
                cmd.env(k, v);
            }
        }
        cmd.env("CLAUDE_CONFIG_DIR", config_dir);
        cmd
    }
}

impl Provider for ClaudeProvider {
    fn kind(&self) -> &'static str {
        "claude"
    }

    fn name(&self) -> &'static str {
        "Claude"
    }

    fn default_model(&self) -> &'static str {
        catalog::DEFAULT_MODEL
    }

    fn models(&self) -> Vec<ModelInfo> {
        catalog::models()
            .into_iter()
            .map(|m| ModelInfo {
                id: m.id,
                name: m.name,
                description: m.description,
                supports_auto_mode: m.supports_auto_mode,
            })
            .collect()
    }

    fn start(&self, req: StartRequest) -> BoxFuture<'_, Result<StartedSession>> {
        let claude = self.claude.clone();
        Box::pin(async move {
            let requested_mode = req.permission_mode.clone();
            let requested_model = req.model.clone();
            let spawn = SpawnConfig {
                claude,
                cwd: req.cwd,
                add_dirs: req.add_dirs,
                config_dir: req.config_dir,
                model: req.model,
                permission_mode: req.permission_mode,
                start: if req.resume {
                    Start::Resume {
                        session_id: req.session_id,
                    }
                } else {
                    Start::New {
                        session_id: req.session_id,
                    }
                },
                env: req.env,
                mcp_servers: req.mcp_servers,
                confinement: req.confinement,
            };
            let transport = spawn.spawn()?;
            let (session, rx, _init) =
                Session::start_for_mode(transport, &requested_mode, &requested_model, None).await?;
            Ok((Arc::new(session) as Arc<dyn AgentSession>, rx))
        })
    }

    fn check_auth<'a>(
        &'a self,
        config_dir: &'a Path,
        env: &'a [(String, String)],
    ) -> BoxFuture<'a, Result<Option<AuthStatus>>> {
        Box::pin(async move {
            let mut cmd = self.auth_command(config_dir, env, &["status", "--json"]);
            cmd.stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            let out = tokio::time::timeout(AUTH_TIMEOUT, cmd.output())
                .await
                .map_err(|_| Error::Timeout)??;
            let s = auth::parse_status(&String::from_utf8_lossy(&out.stdout));
            Ok(Some(AuthStatus {
                signed_in: s.signed_in,
                email: s.email,
            }))
        })
    }

    fn start_login<'a>(
        &'a self,
        config_dir: &'a Path,
        env: &'a [(String, String)],
    ) -> BoxFuture<'a, Result<LoginHandle>> {
        Box::pin(async move {
            let mut cmd = self.auth_command(config_dir, env, &["login"]);
            cmd.stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            let mut child = cmd.spawn()?;
            let stdin = child.stdin.take().expect("piped stdin");
            let mut stdout = BufReader::new(child.stdout.take().expect("piped stdout")).lines();
            let url = tokio::time::timeout(AUTH_TIMEOUT, async {
                while let Ok(Some(line)) = stdout.next_line().await {
                    if let Some(u) = auth::find_url(&line) {
                        return Some(u.to_owned());
                    }
                }
                None
            })
            .await
            .map_err(|_| Error::Timeout)?
            .ok_or_else(|| Error::Refused("claude auth login gave no sign-in page".into()))?;
            Ok(LoginHandle {
                url,
                user_code: None,
                child,
                stdin,
                _stdout: stdout,
            })
        })
    }
}
