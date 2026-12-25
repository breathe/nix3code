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
pub const STRIPPED_ENV: &[&str] = &[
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

/// Extract Codex's one-time device authorization code (e.g. `H9VO-8EXVE`) from a line of
/// `codex login --device-auth` output.
pub fn find_device_code(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.contains(' ') {
        return None;
    }
    let (a, b) = trimmed.split_once('-')?;
    if a.len() >= 3
        && b.len() >= 3
        && a.bytes()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
        && b.bytes()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
    {
        Some(trimmed)
    } else {
        None
    }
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
        let mut args: Vec<OsString> = ["app-server", "--stdio", "-c", "thread_unload_delay_secs=0"]
            .into_iter()
            .map(OsString::from)
            .collect();
        // Codex restores its snapshot after shell startup, overwriting the
        // newly selected devShell and hiding the first-line repair marker.
        if env.iter().any(|(k, _)| k == "BASH_ENV" || k == "ZDOTDIR") {
            args.extend(["--disable".into(), "shell_snapshot".into()]);
        }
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

// Keep the refresh token, API keys and future unknown fields out of provider profiles.
fn access_only(auth: &serde_json::Value, identity: &str) -> Result<serde_json::Value> {
    let tokens = &auth["tokens"];
    if auth["auth_mode"] != "chatgpt"
        || identity.is_empty()
        || tokens["account_id"] != identity
        || ["access_token", "id_token"]
            .iter()
            .any(|k| tokens[k].as_str().is_none_or(str::is_empty))
    {
        return Err(Error::Refused(
            "machine Codex login does not match configured ChatGPT workspace".into(),
        ));
    }
    Ok(
        serde_json::json!({"auth_mode":"chatgpt","tokens":{"id_token":tokens["id_token"],"access_token":tokens["access_token"],"refresh_token":"","account_id":identity},"last_refresh":auth["last_refresh"]}),
    )
}

impl Provider for CodexProvider {
    fn machine_login(
        &self,
        home: &Path,
        profile: &Path,
        identity: &str,
    ) -> Result<Arc<dyn Provider>> {
        use std::os::unix::fs::OpenOptionsExt;
        let source = std::fs::File::open(home.join(".codex/auth.json"))?;
        let auth: serde_json::Value = serde_json::from_reader(source)
            .map_err(|_| Error::Refused("invalid machine Codex login".into()))?;
        let session = access_only(&auth, identity)?;
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(profile.join("auth.json"))?;
        serde_json::to_writer(file, &session)
            .map_err(|_| Error::Refused("cannot stage Codex login".into()))?;
        Ok(Arc::new(Self::new(self.codex.clone())))
    }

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
            let (url, user_code) = tokio::time::timeout(AUTH_TIMEOUT, async {
                let mut url: Option<String> = None;
                let mut code: Option<String> = None;
                while let Ok(Some(line)) = stdout.next_line().await {
                    if url.is_none()
                        && let Some(u) = find_url(&line)
                    {
                        url = Some(u.to_owned());
                    }
                    if code.is_none()
                        && let Some(c) = find_device_code(&line)
                    {
                        code = Some(c.to_owned());
                    }
                    if url.is_some() && code.is_some() {
                        break;
                    }
                }
                (url, code)
            })
            .await
            .map_err(|_| Error::Timeout)?;
            let url =
                url.ok_or_else(|| Error::Refused("codex login gave no sign-in page".into()))?;
            let user_code = user_code.ok_or_else(|| {
                Error::Refused("codex login --device-auth gave no one-time device code".into())
            })?;
            Ok(LoginHandle {
                url,
                user_code: Some(user_code),
                child,
                stdin,
                _stdout: stdout,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn machine_login_pins_workspace_and_omits_refresh_credentials() {
        let native = serde_json::json!({"auth_mode":"chatgpt","OPENAI_API_KEY":"hidden","tokens":{"account_id":"one","id_token":"id","access_token":"access","refresh_token":"hidden","unknown":"hidden"}});
        assert!(access_only(&native, "two").is_err());
        let session = access_only(&native, "one").unwrap();
        assert_eq!(session["tokens"]["access_token"], "access");
        assert_eq!(session["tokens"]["refresh_token"], "");
        assert!(!session.to_string().contains("hidden"));
    }

    #[test]
    fn parses_real_codex_device_auth_output() {
        let sample = "\nWelcome to Codex [v0.179.0]\n\
OpenAI's command-line coding agent\n\n\
Follow these steps to sign in with ChatGPT using device code authorization:\n\n\
1. Open this link in your browser and sign in to your account\n\
   https://auth.openai.com/codex/device\n\n\
2. Enter this one-time code (expires in 15 minutes)\n\
   H9VO-8EXVE\n\n\
Continue only if you started this login in Codex.\n";
        let mut url = None;
        let mut code = None;
        for line in sample.lines() {
            if url.is_none() {
                url = find_url(line);
            }
            if code.is_none() {
                code = find_device_code(line);
            }
        }
        assert_eq!(url, Some("https://auth.openai.com/codex/device"));
        assert_eq!(code, Some("H9VO-8EXVE"));
    }
}
