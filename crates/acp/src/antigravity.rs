//! Antigravity (`agy acp`) provider built on top of the shared ACP session driver.
//!
//! Each Antigravity account gets its own `GEMINI_HOME` with `AGY_ACP_FORCE_FILE_STORAGE=1`
//! and `SSH_CONNECTION` set so `agy` stores Google OAuth credentials inside that account
//! directory instead of sharing a single OS keychain entry across logins.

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

use crate::session::{AcpSession, SessionOptions};

const AUTH_TIMEOUT: Duration = Duration::from_secs(45);
const AUTH_METHOD: &str = "oauth-personal";
/// Subdirectory beneath `--gemini-dir` where `agy acp` stores profile credentials and state.
/// Note: `agy` joins `--app-data-dir` beneath `--gemini-dir` even when absolute, so keep it relative.
pub const APP_DATA_DIR_NAME: &str = "antigravity-acp";

/// Build the CLI argument list for `agy acp`, always pinning `--gemini-dir` and
/// `--app-data-dir` to the isolated account directory so `agy` never falls back to ambient
/// `$HOME/.gemini`.
pub fn acp_args(config_dir: &Path, add_dirs: &[PathBuf], login: bool) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec![OsString::from("acp")];
    if login {
        args.push(OsString::from("--login"));
    } else {
        args.push(OsString::from("--stdio"));
        args.push(OsString::from("--disable-telemetry"));
    }
    args.push(OsString::from("--gemini-dir"));
    args.push(config_dir.as_os_str().to_os_string());
    args.push(OsString::from("--app-data-dir"));
    args.push(OsString::from(APP_DATA_DIR_NAME));
    for dir in add_dirs {
        args.push(OsString::from("--add-dir"));
        args.push(dir.as_os_str().to_os_string());
    }
    args
}

/// Environment keys stripped before launching `agy` so ambient credentials or user config
/// cannot leak across isolated account directories.
pub const STRIPPED_ENV: &[&str] = &[
    "HOME",
    "XDG_CONFIG_HOME",
    "XDG_STATE_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GOOGLE_CLOUD_PROJECT",
    "GOOGLE_CLOUD_LOCATION",
    "GOOGLE_CLOUD_QUOTA_PROJECT",
    "GOOGLE_GENAI_USE_VERTEXAI",
    "GCLOUD_PROJECT",
    "CLOUDSDK_CORE_PROJECT",
    "AGY_ACP_CCPA_PROJECT",
    "AGY_ACP_ENABLE_OAUTH",
    "GEMINI_HOME",
    "AGY_ACP_FORCE_FILE_STORAGE",
    "AGY_CLI_DISABLE_AUTO_UPDATE",
    "BROWSER",
    "PYTHONUNBUFFERED",
];

/// Build the isolated child environment for an `agy` process in `config_dir`.
pub fn child_env(base: &[(String, String)], config_dir: &Path) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = base
        .iter()
        .filter(|(k, _)| !STRIPPED_ENV.iter().any(|drop| k.eq_ignore_ascii_case(drop)))
        .cloned()
        .collect();
    let has_ssh = out
        .iter()
        .any(|(k, v)| k == "SSH_CONNECTION" && !v.is_empty());
    if !has_ssh {
        // agy 1.5+ ignores AGY_ACP_FORCE_FILE_STORAGE unless it sees SSH_CONNECTION,
        // otherwise keeping one shared OS keyring item across profiles.
        out.push(("SSH_CONNECTION".into(), "127.0.0.1 0 127.0.0.1 0".into()));
    }
    let tmp = config_dir.join("tmp");
    let _ = std::fs::create_dir_all(&tmp);
    let _ = std::fs::create_dir_all(config_dir);
    out.push(("HOME".into(), config_dir.to_string_lossy().into_owned()));
    out.push((
        "GEMINI_HOME".into(),
        config_dir.to_string_lossy().into_owned(),
    ));
    out.push(("AGY_ACP_FORCE_FILE_STORAGE".into(), "1".into()));
    out.push(("AGY_CLI_DISABLE_AUTO_UPDATE".into(), "true".into()));
    out.push(("PYTHONUNBUFFERED".into(), "1".into()));
    out.push(("TMPDIR".into(), tmp.to_string_lossy().into_owned()));
    out
}

/// Extract an `https://` sign-in URL from a line of `agy acp --login` output.
pub fn find_url(line: &str) -> Option<&str> {
    line.split_whitespace().find(|w| w.starts_with("https://"))
}

/// Whether an ACP error from `authenticate` means the account is simply not signed in.
pub fn is_sign_in_required(err: &Error) -> bool {
    match err {
        Error::Refused(msg) => {
            msg.contains("-32000")
                || msg.contains("No browser is available here")
                || msg.to_ascii_lowercase().contains("sign in")
                || msg.to_ascii_lowercase().contains("not authenticated")
        }
        _ => false,
    }
}

/// Drives the pinned `agy` CLI (`agy acp`) as a [`Provider`].
pub struct AntigravityProvider {
    /// Absolute path to the pinned `agy` binary.
    agy: PathBuf,
    machine_home: Option<PathBuf>,
}

impl AntigravityProvider {
    pub fn new(agy: PathBuf) -> Self {
        Self {
            agy,
            machine_home: None,
        }
    }

    fn spawn_acp(
        &self,
        cwd: Option<&Path>,
        add_dirs: &[PathBuf],
        config_dir: &Path,
        env: &[(String, String)],
        confinement: Option<&ConfinementPolicy>,
    ) -> std::io::Result<Transport> {
        assert!(self.agy.is_absolute(), "agy must be an absolute path");
        assert!(
            config_dir.is_absolute(),
            "config_dir must be an absolute path"
        );
        let args = acp_args(config_dir, add_dirs, false);
        let mut cmd = build_command(confinement, &self.agy, &args)?;
        let mut child = child_env(env, config_dir);
        if let Some(home) = &self.machine_home {
            child.retain(|(k, _)| {
                !matches!(
                    k.as_str(),
                    "HOME" | "SSH_CONNECTION" | "AGY_ACP_FORCE_FILE_STORAGE" | "GEMINI_HOME"
                )
            });
            child.push(("HOME".into(), home.to_string_lossy().into_owned()));
        }
        cmd.env_clear()
            .envs(child)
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
            description: "Antigravity's default model".into(),
            supports_auto_mode: Some(true),
        },
        ModelInfo {
            id: "gemini-4-neon".into(),
            name: "Gemini 4 Neon".into(),
            description: "High-capability reasoning and coding".into(),
            supports_auto_mode: Some(true),
        },
        ModelInfo {
            id: "gemini-4-pro".into(),
            name: "Gemini 4 Pro".into(),
            description: "Balanced reasoning and coding".into(),
            supports_auto_mode: Some(true),
        },
        ModelInfo {
            id: "gemini-4-flash".into(),
            name: "Gemini 4 Flash".into(),
            description: "Fast everyday tasks".into(),
            supports_auto_mode: Some(true),
        },
    ]
}

impl Provider for AntigravityProvider {
    fn machine_login(&self, home: &Path, _: &Path, identity: &str) -> Result<Arc<dyn Provider>> {
        if identity != "system" || !cfg!(target_os = "macos") {
            return Err(Error::Refused(
                "Antigravity machine login requires the macOS system account".into(),
            ));
        }
        Ok(Arc::new(Self {
            agy: self.agy.clone(),
            machine_home: Some(home.to_owned()),
        }))
    }

    fn kind(&self) -> &'static str {
        "antigravity"
    }

    fn name(&self) -> &'static str {
        "Antigravity"
    }

    fn default_model(&self) -> &'static str {
        DEFAULT_MODEL
    }

    fn models(&self) -> Vec<ModelInfo> {
        default_models()
    }

    fn start(&self, req: StartRequest) -> BoxFuture<'_, Result<StartedSession>> {
        Box::pin(async move {
            let transport = self.spawn_acp(
                Some(&req.cwd),
                &req.add_dirs,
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
                auth_method_id: Some(AUTH_METHOD.into()),
                client_name: "nix3code".into(),
                mcp_servers: req.mcp_servers,
            };
            let (session, rx) = AcpSession::start(transport, opts, None).await?;
            Ok((Arc::new(session) as Arc<dyn AgentSession>, rx))
        })
    }

    fn check_auth<'a>(
        &'a self,
        config_dir: &'a Path,
        env: &'a [(String, String)],
    ) -> BoxFuture<'a, Result<Option<AuthStatus>>> {
        Box::pin(async move {
            let transport = self.spawn_acp(None, &[], config_dir, env, None)?;
            match AcpSession::probe_auth(transport, AUTH_METHOD, "nix3code").await {
                Ok(()) => Ok(Some(AuthStatus {
                    signed_in: true,
                    email: None,
                })),
                Err(e) if is_sign_in_required(&e) => Ok(Some(AuthStatus {
                    signed_in: false,
                    email: None,
                })),
                Err(e) => Err(e),
            }
        })
    }

    fn start_login<'a>(
        &'a self,
        config_dir: &'a Path,
        env: &'a [(String, String)],
    ) -> BoxFuture<'a, Result<LoginHandle>> {
        Box::pin(async move {
            let mut cmd = Command::new(&self.agy);
            cmd.args(acp_args(config_dir, &[], true))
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
            .ok_or_else(|| Error::Refused("agy acp --login gave no sign-in page".into()))?;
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
