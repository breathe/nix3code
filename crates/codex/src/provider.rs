//! Codex (`codex app-server --stdio`) provider built on top of [`CodexSession`].
//!
//! Each Codex account gets its own `CODEX_HOME` directory with ambient OpenAI/Codex
//! credentials stripped so logins never bleed across domains or read `~/.codex` / `~/.t3`.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use nc_agent::{
    AgentSession, AuthStatus, BoxFuture, ConfinementPolicy, Error, LoginHandle, ModelInfo,
    Provider, Result, StartRequest, StartedSession, Transport, confinement::build_command,
};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

use crate::session::{CodexSession, SessionOptions};

const AUTH_TIMEOUT: Duration = Duration::from_secs(45);

/// Environment keys stripped before launching `codex` so ambient credentials or user config
/// cannot leak across isolated account directories.
const STRIPPED_ENV: &[&str] = &[
    "OPENAI_API_KEY",
    "OPENAI_BASE_URL",
    "OPENAI_ORG_ID",
    "OPENAI_ORGANIZATION",
    "OPENAI_PROJECT",
    "CODEX_API_KEY",
    "CODEX_ACCESS_TOKEN",
    "CODEX_HOME",
    "CODEX_SQLITE_HOME",
    "BROWSER",
];

/// Build the isolated child environment for a `codex` process in `config_dir`.
pub fn child_env(base: &[(String, String)], config_dir: &Path) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = base
        .iter()
        .filter(|(k, _)| !STRIPPED_ENV.iter().any(|drop| k.eq_ignore_ascii_case(drop)))
        .cloned()
        .collect();
    let tmp = config_dir.join("tmp");
    let _ = std::fs::create_dir_all(&tmp);
    let _ = std::fs::create_dir_all(config_dir);
    out.push((
        "CODEX_HOME".into(),
        config_dir.to_string_lossy().into_owned(),
    ));
    out.push(("TMPDIR".into(), tmp.to_string_lossy().into_owned()));
    out
}

/// Extract an `https://` sign-in URL from a line of `codex login` output.
pub fn find_url(line: &str) -> Option<&str> {
    line.split_whitespace()
        .map(|w| w.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | '<' | '>' | ',')))
        .find(|w| w.starts_with("https://"))
}

/// Drives the pinned `codex` CLI (`codex app-server --stdio`) as a [`Provider`].
pub struct CodexProvider {
    /// Absolute path to the pinned `codex` binary.
    codex: PathBuf,
}

impl CodexProvider {
    pub fn new(codex: PathBuf) -> Self {
        Self { codex }
    }

    fn spawn_app_server(
        &self,
        cwd: Option<&Path>,
        config_dir: &Path,
        env: &[(String, String)],
        confinement: Option<&ConfinementPolicy>,
    ) -> std::io::Result<Transport> {
        assert!(self.codex.is_absolute(), "codex must be an absolute path");
        assert!(
            config_dir.is_absolute(),
            "config_dir must be an absolute path"
        );
        let args: Vec<OsString> = ["app-server", "--stdio", "-c", "thread_unload_delay_secs=0"]
            .into_iter()
            .map(OsString::from)
            .collect();
        let mut cmd = build_command(confinement, &self.codex, &args)?;
        cmd.env_clear()
            .envs(child_env(env, config_dir))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true);
        if let Some(cwd) = cwd {
            cmd.current_dir(cwd);
        }
        let mut child = cmd.spawn()?;
        Ok(Transport {
            stdin: Box::new(child.stdin.take().expect("piped stdin")),
            stdout: Box::new(child.stdout.take().expect("piped stdout")),
            stderr: Some(Box::new(child.stderr.take().expect("piped stderr"))),
            child: Some(child),
        })
    }
}

pub const DEFAULT_MODEL: &str = "default";

pub fn default_models() -> Vec<ModelInfo> {
    vec![
        ModelInfo {
            id: "default".into(),
            name: "Default".into(),
            description: "Codex's default model".into(),
            supports_auto_mode: None,
        },
        ModelInfo {
            id: "gpt-5.4".into(),
            name: "GPT-5.4".into(),
            description: "Frontier agentic coding and reasoning".into(),
            supports_auto_mode: None,
        },
        ModelInfo {
            id: "gpt-5.3-codex".into(),
            name: "GPT-5.3 Codex".into(),
            description: "Fast coding and repository edits".into(),
            supports_auto_mode: None,
        },
        ModelInfo {
            id: "gpt-5.4-mini".into(),
            name: "GPT-5.4 Mini".into(),
            description: "Lightweight everyday tasks".into(),
            supports_auto_mode: None,
        },
    ]
}

impl Provider for CodexProvider {
    fn kind(&self) -> &'static str {
        "codex"
    }

    fn name(&self) -> &'static str {
        "Codex"
    }

    fn default_model(&self) -> &'static str {
        DEFAULT_MODEL
    }

    fn models(&self) -> Vec<ModelInfo> {
        default_models()
    }

    fn start(&self, req: StartRequest) -> BoxFuture<'_, Result<StartedSession>> {
        Box::pin(async move {
            let transport = self.spawn_app_server(
                Some(&req.cwd),
                &req.config_dir,
                &req.env,
                req.confinement.as_ref(),
            )?;
            let opts = SessionOptions {
                cwd: req.cwd,
                add_dirs: req.add_dirs,
                model: req.model,
                permission_mode: req.permission_mode,
                resume_session_id: req.resume.then_some(req.session_id),
                client_name: "nix3code".into(),
                mcp_servers: req.mcp_servers,
                // macOS Seatbelt cannot be nested: when nix3code confines codex externally,
                // tell Codex to use `externalSandbox` on turns so it does not invoke a nested
                // `sandbox-exec` (which macOS fails with exit 71) while preserving approvalPolicy
                // and approvalsReviewer (`user` / `auto_review`).
                externally_confined: cfg!(target_os = "macos") && req.confinement.is_some(),
            };
            let (session, rx) = CodexSession::start(transport, opts, None).await?;
            Ok((Arc::new(session) as Arc<dyn AgentSession>, rx))
        })
    }

    fn check_auth<'a>(
        &'a self,
        config_dir: &'a Path,
        env: &'a [(String, String)],
    ) -> BoxFuture<'a, Result<Option<AuthStatus>>> {
        Box::pin(async move {
            let transport = self.spawn_app_server(None, config_dir, env, None)?;
            let status = CodexSession::probe_auth(transport, "nix3code").await?;
            Ok(Some(status))
        })
    }

    fn start_login<'a>(
        &'a self,
        config_dir: &'a Path,
        env: &'a [(String, String)],
    ) -> BoxFuture<'a, Result<LoginHandle>> {
        Box::pin(async move {
            let mut cmd = Command::new(&self.codex);
            cmd.args(["login", "--device-auth"])
                .env_clear()
                .envs(child_env(env, config_dir))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            let mut child = cmd.spawn()?;
            let stdin = child.stdin.take().expect("piped stdin");
            let mut stdout = BufReader::new(child.stdout.take().expect("piped stdout")).lines();
            let url = tokio::time::timeout(AUTH_TIMEOUT, async {
                while let Ok(Some(line)) = stdout.next_line().await {
                    if let Some(u) = find_url(&line) {
                        return Some(u.to_owned());
                    }
                }
                None
            })
            .await
            .map_err(|_| Error::Timeout)?
            .ok_or_else(|| Error::Refused("codex login gave no sign-in page".into()))?;
            Ok(LoginHandle {
                url,
                child,
                stdin,
                _stdout: stdout,
            })
        })
    }
}
