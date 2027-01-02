//! Orchestration: commands become events in the store, and each thread with a live provider
//! process has a pump that turns the adapter's events into more of them.
//!
//! The store is the source of truth. A restart finds the turns still marked running, ends them
//! as interrupted by the restart, and continues each one in a new turn that resumes the
//! provider session, at most three times in a row within five minutes.

mod accounts;
pub(crate) mod agent_tools;
pub(crate) mod checkpoints;
mod fs;
mod pump;
pub mod schedules;
mod terminals;
mod threads;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use nc_agent::{
    AgentSession, AuthStatus, BoxFuture, LoginHandle, McpServerConfig, ModelInfo, Provider,
    StartRequest, StartedSession, Transport,
};
use nc_claude::{Session, SpawnConfig, Start};
use nc_protocol::{Delta, Event, Outcome, Shell, Stored, ThreadDetail, wire::ops};
use nc_store::Store;
use tokio::process::Command;
use tokio::sync::{broadcast, mpsc, oneshot};

use checkpoints::checkpoint_after;

/// Sent as the user message of a turn that continues one cut short by a restart.
pub const CONTINUE_PROMPT: &str = "Continue where you left off. Your last turn was cut short, so a command or other action it started may have finished or may still be running. Before you repeat one that changes state, confirm it did not take effect and is not still running; if you cannot tell, say so instead of repeating it.";

/// At most this many continuations in a row...
const MAX_CONTINUATIONS: usize = 3;
/// ...counting only those started within this window.
const CONTINUATION_WINDOW_MS: i64 = 5 * 60 * 1000;
/// How often streamed text is written to the log.
pub(super) const FLUSH_EVERY: Duration = Duration::from_millis(100);
pub(super) const AUTH_TIMEOUT: Duration = Duration::from_secs(30);

/// Starts provider processes. Tests pass a fake.
pub trait Launcher: Send + Sync + 'static {
    fn launch(&self, cfg: &SpawnConfig) -> std::io::Result<Transport>;

    /// `claude auth <args>` for the login in `config_dir`, ready to spawn with piped stdin
    /// and stdout. `None` when there is no real CLI to ask (most tests).
    fn auth(&self, _cfg: &Config, _config_dir: &Path, _args: &[&str]) -> Option<Command> {
        None
    }
}

pub struct ProcessLauncher;

impl Launcher for ProcessLauncher {
    fn launch(&self, cfg: &SpawnConfig) -> std::io::Result<Transport> {
        cfg.spawn()
    }

    fn auth(&self, cfg: &Config, config_dir: &Path, args: &[&str]) -> Option<Command> {
        let mut cmd = Command::new(&cfg.claude);
        cmd.arg("auth").args(args).env_clear();
        for (k, v) in nc_claude::child_env(&cfg.env) {
            // `open` and `xdg-open` resolve to no-ops first: the sign-in page is shown by the
            // app that asked, not opened in a browser on the server.
            if k == "PATH" {
                cmd.env("PATH", format!("{}:{v}", shims(&cfg.home).display()));
            } else {
                cmd.env(k, v);
            }
        }
        cmd.env("CLAUDE_CONFIG_DIR", config_dir);
        Some(cmd)
    }
}

fn shims(home: &Path) -> PathBuf {
    home.join("shims")
}

/// Write the no-op browser openers `claude auth login` finds first on its PATH.
fn write_shims(home: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = shims(home);
    std::fs::create_dir_all(&dir)?;
    for name in ["open", "xdg-open"] {
        let path = dir.join(name);
        std::fs::write(&path, "#!/bin/sh\nexit 0\n")?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

/// Adapts a [`Launcher`] (used by tests and single-provider callers of [`Engine::open`]) into
/// a Claude [`Provider`].
struct LauncherClaudeProvider {
    cfg: Config,
    launcher: Arc<dyn Launcher>,
}

impl Provider for LauncherClaudeProvider {
    fn kind(&self) -> &'static str {
        "claude"
    }

    fn name(&self) -> &'static str {
        "Claude"
    }

    fn default_model(&self) -> &'static str {
        nc_claude::catalog::DEFAULT_MODEL
    }

    fn models(&self) -> Vec<ModelInfo> {
        nc_claude::catalog::models()
            .into_iter()
            .map(|m| ModelInfo {
                id: m.id,
                name: m.name,
                description: m.description,
                supports_auto_mode: m.supports_auto_mode,
            })
            .collect()
    }

    fn start(&self, req: StartRequest) -> BoxFuture<'_, nc_agent::Result<StartedSession>> {
        let spawn = SpawnConfig {
            claude: self.cfg.claude.clone(),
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
        let launcher = self.launcher.clone();
        Box::pin(async move {
            let t = launcher.launch(&spawn)?;
            let (session, events, _init) = Session::start(t, None).await?;
            Ok((Arc::new(session) as Arc<dyn AgentSession>, events))
        })
    }

    fn check_auth<'a>(
        &'a self,
        config_dir: &'a Path,
        _env: &'a [(String, String)],
    ) -> BoxFuture<'a, nc_agent::Result<Option<AuthStatus>>> {
        Box::pin(async move {
            let Some(mut cmd) = self
                .launcher
                .auth(&self.cfg, config_dir, &["status", "--json"])
            else {
                return Ok(None);
            };
            cmd.stdin(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            let out = tokio::time::timeout(AUTH_TIMEOUT, cmd.output())
                .await
                .map_err(|_| nc_agent::Error::Timeout)??;
            let status = nc_claude::auth::parse_status(&String::from_utf8_lossy(&out.stdout));
            Ok(Some(AuthStatus {
                signed_in: status.signed_in,
                email: status.email,
            }))
        })
    }

    fn start_login<'a>(
        &'a self,
        config_dir: &'a Path,
        _env: &'a [(String, String)],
    ) -> BoxFuture<'a, nc_agent::Result<LoginHandle>> {
        use tokio::io::AsyncBufReadExt as _;
        Box::pin(async move {
            let Some(mut cmd) = self.launcher.auth(&self.cfg, config_dir, &["login"]) else {
                return Err(nc_agent::Error::Refused(
                    "this server can't sign in to Claude".into(),
                ));
            };
            cmd.stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            let mut child = cmd.spawn()?;
            let stdin = child.stdin.take().expect("piped stdin");
            let mut lines =
                tokio::io::BufReader::new(child.stdout.take().expect("piped stdout")).lines();
            let url = tokio::time::timeout(AUTH_TIMEOUT, async {
                while let Ok(Some(line)) = lines.next_line().await {
                    if let Some(url) = nc_claude::auth::find_url(&line) {
                        return Some(url.to_owned());
                    }
                }
                None
            })
            .await
            .map_err(|_| nc_agent::Error::Timeout)?
            .ok_or_else(|| {
                nc_agent::Error::Refused("claude auth login gave no sign-in page".into())
            })?;
            Ok(LoginHandle {
                url,
                user_code: None,
                child,
                stdin,
                _stdout: lines,
            })
        })
    }
}

/// Whether OS-level process confinement is required when launching real agent CLIs.
/// Production (`nix3code serve`) defaults to [`ConfinementMode::Required`] and fails closed
/// if the OS confinement backend cannot run — never silently downgrading to unconfined.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfinementMode {
    Required,
    Disabled,
}

#[derive(Clone)]
pub struct Config {
    /// nix3code's home: the database and the account directories live here.
    pub home: PathBuf,
    /// The pinned `claude`, by absolute path.
    pub claude: PathBuf,
    /// The pinned `git`, by absolute path.
    pub git: PathBuf,
    /// The environment agents run with (the user's login-shell environment).
    pub env: Vec<(String, String)>,
    pub permission_mode: String,
    /// How long an interrupt may go unanswered before the session is killed (10 s in use).
    pub interrupt_grace: Duration,
}

/// Written by a graceful shutdown; a restart without it was a crash.
const CLEAN_SHUTDOWN: &str = "clean-shutdown";

#[derive(Debug)]
pub enum Error {
    Store(nc_store::Error),
    NotFound(String),
    /// The request can't be done as asked.
    Invalid(String),
    /// The thread already has a running turn.
    Busy(String),
    /// The thread has no running turn, or no such open request.
    NotRunning(String),
    Provider(String),
    Io(std::io::Error),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Store(e) => write!(f, "{e}"),
            Error::NotFound(what) => write!(f, "not found: {what}"),
            Error::Invalid(why) => write!(f, "{why}"),
            Error::Busy(t) => write!(f, "thread {t} is already running a turn"),
            Error::NotRunning(what) => write!(f, "not running: {what}"),
            Error::Provider(e) => write!(f, "provider: {e}"),
            Error::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<nc_store::Error> for Error {
    fn from(e: nc_store::Error) -> Self {
        Error::Store(e)
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// What subscribers receive: logged events, streamed text ahead of the log, and PTY output.
#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum Push {
    Event(Stored),
    Delta(Delta),
    TerminalOutput {
        terminal_id: String,
        offset: u64,
        data: Vec<u8>,
    },
    TerminalExit {
        terminal_id: String,
        code: Option<i32>,
        signal: Option<i32>,
    },
}

/// On-demand synchronous renewal callback for a live session's MCP bridge credentials.
pub type McpRenewFn = Arc<dyn Fn() -> std::result::Result<(), String> + Send + Sync>;

/// RAII guard for one agent session's auto-wired local MCP bridge credentials (`0600` file
/// and short-lived thread-attenuated Biscuit token). Supports on-demand renewal (for example
/// after host sleep) and background rotation; dropping it cancels renewal, revokes all tokens
/// minted for the session, and removes the temporary credentials directory.
pub struct McpSessionGuard {
    pub server: McpServerConfig,
    renew: Option<McpRenewFn>,
    on_drop: Option<Box<dyn FnOnce() + Send>>,
}

impl McpSessionGuard {
    pub fn new(server: McpServerConfig, on_drop: impl FnOnce() + Send + 'static) -> Self {
        Self {
            server,
            renew: None,
            on_drop: Some(Box::new(on_drop)),
        }
    }

    pub fn with_renew(
        server: McpServerConfig,
        renew: McpRenewFn,
        on_drop: impl FnOnce() + Send + 'static,
    ) -> Self {
        Self {
            server,
            renew: Some(renew),
            on_drop: Some(Box::new(on_drop)),
        }
    }

    pub fn renew_handle(&self) -> Option<McpRenewFn> {
        self.renew.clone()
    }
}

impl Drop for McpSessionGuard {
    fn drop(&mut self) {
        if let Some(f) = self.on_drop.take() {
            f();
        }
    }
}

/// Mints per-session local MCP bridge credentials for spawned agent processes, verifying that
/// the thread still belongs to `expected_domain` (captured when the session environment was built).
pub trait McpBridgeFactory: Send + Sync + 'static {
    fn mint_for_thread(
        &self,
        thread_id: &str,
        expected_domain: Option<&str>,
    ) -> std::result::Result<McpSessionGuard, String>;
}

#[derive(Clone)]
pub struct Engine {
    pub(super) inner: Arc<Inner>,
}

type InFlightSendMap = HashMap<
    (String, String, String),
    tokio::sync::watch::Receiver<Option<std::result::Result<agent_tools::SendReceipt, String>>>,
>;

struct Ended {
    thread_id: String,
    turn_id: String,
    wake: bool,
    parent: Option<(String, u8)>,
}

/// A live provider session, the specific turn id currently submitted to it (if any), and the
/// authorization domain active when that process was started.
/// Binding `turn_id` prevents a retired pump from ending a replacement session's turn; binding
/// `domain_id` prevents reusing a process started under another domain's authorities even when
/// no MCP bridge renewal handle is attached (such as sessions started during `recover()`).
pub(super) struct LiveRun {
    pub(super) session: Arc<dyn AgentSession>,
    pub(super) turn_id: Option<String>,
    pub(super) domain_id: Option<String>,
}

pub(super) struct Inner {
    pub(super) cfg: Config,
    pub(super) providers: Vec<Arc<dyn Provider>>,
    pub(super) subscriptions: Mutex<Option<HashMap<String, Option<String>>>>,
    pub(super) store: Mutex<Store>,
    pub(crate) admission_views: Mutex<HashMap<String, crate::admissions::Snapshot>>,
    pub(crate) admission_cancels: Mutex<HashMap<String, oneshot::Sender<()>>>,
    /// Events and deltas on one channel, so every subscriber sees them in the order they happened.
    pub(super) pushes: broadcast::Sender<Push>,
    /// Live provider sessions, by thread.
    pub(super) runs: Mutex<HashMap<String, LiveRun>>,
    /// Optional factory that mints per-session attenuated MCP bridge configs.
    pub(super) mcp_factory: Mutex<Option<Arc<dyn McpBridgeFactory>>>,
    /// Live interactive PTY terminals, by terminal id.
    terminals: Mutex<HashMap<String, Arc<terminals::TerminalSession>>>,
    /// Pending in-memory secret prompts keyed by request_id; secrets never enter SQLite.
    pub(super) secret_waiters:
        Mutex<HashMap<String, oneshot::Sender<std::result::Result<String, String>>>>,
    /// Pending host-side boundary operation approval waiters keyed by request_id.
    pub(crate) approval_waiters:
        Mutex<HashMap<String, oneshot::Sender<crate::provable_ops::ApprovalDecision>>>,
    /// Set by a graceful shutdown: provider exits are expected, not failures.
    pub(super) shutting_down: AtomicBool,
    /// Sign-ins in progress, by account.
    pub(super) logins: tokio::sync::Mutex<HashMap<String, LoginHandle>>,
    /// Serialize status observations for one account from snapshot through publication.
    pub(super) probes: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Threads that may have gone idle with messages queued; the queue runner reads this.
    pub(super) idle: mpsc::UnboundedSender<String>,
    pub(super) git: crate::git::Git,
    /// Each running turn's snapshot from when it started, by turn.
    pub(super) before: Mutex<HashMap<String, String>>,
    /// Ended turns carry a queue wake flag and an optional parent to wake. Each is
    /// snapshotted before the thread's next queued message starts.
    ended: mpsc::UnboundedSender<Ended>,
    /// In-flight `thread_send` deduplication keyed by `(caller_thread_id, target_thread_id, client_request_id)`.
    pub(super) in_flight_sends: Arc<Mutex<InFlightSendMap>>,
    /// Per-thread turn lifecycle lock serializing provider startup/submission (`start_turn_from`)
    /// with turn-pinned interruption (`interrupt_turn`) so cancellation can neither race provider
    /// startup nor interrupt a replacement turn on a reused session.
    pub(super) thread_ops: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Host-side Nix devShell resolver and cache (`provable shell-env`).
    pub(super) devshell: crate::devshell::DevShellResolver,
    /// DevShell declaration fingerprint active on each thread's live provider session.
    pub(super) session_devshell_fp: Mutex<HashMap<String, Option<String>>>,
    /// On-demand MCP credential renewal handle for each thread's live provider session.
    pub(super) session_mcp_renew: Mutex<HashMap<String, McpRenewFn>>,
    /// Optional test override for the host Provable `status.json` path.
    pub(crate) status_path_override: Mutex<Option<PathBuf>>,
    /// Optional server-pinned `bwrap` binary path on Linux for OS confinement.
    pub(crate) bwrap: Mutex<Option<PathBuf>>,
    /// Whether OS process confinement is required (fail-closed) or explicitly disabled.
    pub(crate) confinement_mode: Mutex<ConfinementMode>,
    /// Cached probe result of whether OS process confinement is usable in this environment.
    pub(crate) confinement_probe: Mutex<Option<std::result::Result<(), String>>>,
    /// True when domains and accounts are managed declaratively (`nix3code.server.v1`).
    pub(crate) managed: AtomicBool,
    /// Ensures the background scheduler task starts once, only after `recover()` completes.
    pub(super) scheduler_started: AtomicBool,
    /// Wakes the background scheduler loop when schedules change, recover, or shut down.
    pub(super) schedule_wake: Arc<tokio::sync::Notify>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.schedule_wake.notify_one();
    }
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

pub(crate) fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

impl Engine {
    /// Open the store under `cfg.home` with a single Claude provider backed by `launcher`.
    /// Call [`Engine::recover`] next. Needs a tokio runtime: it starts the task that runs
    /// queued messages. Uses [`ConfinementMode::Disabled`] because callers pass a test `Launcher`.
    pub fn open(cfg: Config, launcher: Arc<dyn Launcher>) -> Result<Engine> {
        let claude: Arc<dyn Provider> = Arc::new(LauncherClaudeProvider {
            cfg: cfg.clone(),
            launcher,
        });
        let engine = Self::open_with_providers(cfg, vec![claude])?;
        engine.set_confinement_mode(ConfinementMode::Disabled);
        Ok(engine)
    }

    /// Open the store under `cfg.home` with the given set of coding-agent providers.
    /// Call [`Engine::recover`] next. Needs a tokio runtime.
    pub fn open_with_providers(cfg: Config, providers: Vec<Arc<dyn Provider>>) -> Result<Engine> {
        std::fs::create_dir_all(&cfg.home)?;
        let store = Store::open(&cfg.home.join("state.sqlite"))?;
        write_shims(&cfg.home)?;
        let (idle, mut went_idle) = mpsc::unbounded_channel::<String>();
        let (ended, mut turns_ended) = mpsc::unbounded_channel::<Ended>();
        let git = crate::git::Git::new(cfg.git.clone(), cfg.home.join("tmp"));
        let engine = Engine {
            inner: Arc::new(Inner {
                cfg,
                providers,
                subscriptions: Mutex::default(),
                store: Mutex::new(store),
                admission_views: Mutex::default(),
                admission_cancels: Mutex::default(),
                pushes: broadcast::channel(8192).0,
                runs: Mutex::default(),
                mcp_factory: Mutex::default(),
                terminals: Mutex::default(),
                secret_waiters: Mutex::default(),
                approval_waiters: Mutex::default(),
                shutting_down: AtomicBool::new(false),
                logins: tokio::sync::Mutex::default(),
                probes: Mutex::default(),
                idle,
                git,
                before: Mutex::default(),
                ended,
                in_flight_sends: Arc::new(Mutex::default()),
                thread_ops: Mutex::default(),
                devshell: crate::devshell::DevShellResolver::default(),
                session_devshell_fp: Mutex::default(),
                session_mcp_renew: Mutex::default(),
                status_path_override: Mutex::default(),
                bwrap: Mutex::default(),
                confinement_mode: Mutex::new(ConfinementMode::Required),
                confinement_probe: Mutex::default(),
                managed: AtomicBool::new(false),
                scheduler_started: AtomicBool::new(false),
                schedule_wake: Arc::new(tokio::sync::Notify::new()),
            }),
        };
        // The queue runner: when a thread goes idle, its oldest queued message starts a turn.
        // It ends with the engine, whose drop closes the channel.
        let weak = Arc::downgrade(&engine.inner);
        tokio::spawn(async move {
            while let Some(thread_id) = went_idle.recv().await {
                let Some(inner) = weak.upgrade() else { break };
                Engine { inner }.run_queue(&thread_id).await;
            }
        });
        // The checkpointer: what each turn changed, captured once it ended, then the queue.
        let weak = Arc::downgrade(&engine.inner);
        tokio::spawn(async move {
            while let Some(Ended {
                thread_id,
                turn_id,
                wake,
                parent,
            }) = turns_ended.recv().await
            {
                let Some(inner) = weak.upgrade() else { break };
                tokio::spawn(async move {
                    let captured = inner.clone();
                    let (t, u) = (thread_id.clone(), turn_id.clone());
                    let _ =
                        tokio::task::spawn_blocking(move || checkpoint_after(&captured, &t, &u))
                            .await;
                    if wake {
                        let _ = inner.idle.send(thread_id.clone());
                    }
                    if let Some((parent, _)) = parent {
                        let _ = inner.idle.send(parent);
                    }
                });
            }
        });
        Ok(engine)
    }

    /// Verify that `thread_id` still exists, is active (not archived), and still satisfies
    /// its authorization domain constraints, returning its current domain id. Used before
    /// renewing a live session's MCP bridge grant so revoked authority is never extended.
    pub(crate) fn verify_active_thread_domain(&self, thread_id: &str) -> Result<Option<String>> {
        let shell = self.execution_shell()?;
        let thread = shell
            .threads
            .iter()
            .find(|t| t.id == thread_id)
            .ok_or_else(|| Error::NotFound(format!("thread {thread_id}")))?;
        if thread.archived {
            return Err(Error::Invalid(format!("thread {thread_id} is archived")));
        }
        Ok(agent_tools::thread_domain_id(&shell, thread)?.map(str::to_owned))
    }

    /// Directory holding this server's state (`state.sqlite`, `mcp-runs/`, `worktrees/`, ...).
    pub fn home(&self) -> &Path {
        &self.inner.cfg.home
    }

    /// Register the per-session local MCP bridge factory (wired by [`crate::listener::Server`]).
    pub fn set_mcp_factory(&self, factory: Arc<dyn McpBridgeFactory>) {
        *self.inner.mcp_factory.lock().unwrap() = Some(factory);
    }

    /// Configure the pinned `provable` binary used on the host to resolve project Nix devShells
    /// via `provable shell-env --flake <dir> --format posix`.
    pub fn set_provable(&self, path: PathBuf) {
        self.inner.devshell.set_provable(path);
    }

    /// Configure the pinned `bwrap` binary used on Linux for OS-level agent process confinement.
    pub fn set_bwrap(&self, path: PathBuf) {
        *self.inner.bwrap.lock().unwrap() = Some(path);
        *self.inner.confinement_probe.lock().unwrap() = None;
    }

    /// Explicitly set whether OS process confinement is required (fail-closed) or disabled.
    /// Production defaults to [`ConfinementMode::Required`].
    pub fn set_confinement_mode(&self, mode: ConfinementMode) {
        *self.inner.confinement_mode.lock().unwrap() = mode;
        *self.inner.confinement_probe.lock().unwrap() = None;
    }

    /// Active confinement boundary name reported to clients (`"macos-seatbelt"`, `"linux-bwrap"`,
    /// or `"unconfined"`).
    pub fn confinement_label(&self) -> &'static str {
        match *self.inner.confinement_mode.lock().unwrap() {
            ConfinementMode::Required => nc_agent::ConfinementPolicy::backend_name(),
            ConfinementMode::Disabled => "unconfined",
        }
    }

    /// End the turns a previous process left running, and continue them where allowed.
    pub async fn recover(&self) -> Result<()> {
        // A crash during a legacy import can leave an access token on
        // disk. Clean only our uniquely named scratch directories before resume.
        for entry in std::fs::read_dir(self.home())? {
            let entry = entry?;
            if entry.file_type()?.is_dir()
                && entry
                    .file_name()
                    .to_str()
                    .and_then(|name| name.strip_prefix("machine-login-"))
                    .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok())
            {
                std::fs::remove_dir_all(entry.path())?;
            }
        }
        // A graceful shutdown (an update, a dev restart) doesn't count toward the crash cap.
        let marker = self.inner.cfg.home.join(CLEAN_SHUTDOWN);
        let cause = if std::fs::remove_file(&marker).is_ok() {
            "server_shutdown"
        } else {
            "server_restart"
        };
        let running = self.inner.store.lock().unwrap().running_threads()?;
        for thread in running {
            let Some(turn_id) = thread.active_turn_id.clone() else {
                continue;
            };
            // Decide before closing the turn so the last interruption and
            // its parent notice commit together when the crash cap is reached.
            // A child turn explicitly cancelled by its parent before the crash
            // stays cancelled (no resurrection and no spurious parent wakeup).
            let (suppressed, turn_pin, legacy_scheduled) = {
                let store = self.inner.store.lock().unwrap();
                let suppressed = store.is_turn_wakeup_suppressed(&turn_id)?;
                let turn_pin = store.turn_schedule_pin(&turn_id)?;
                let legacy_scheduled = turn_pin.is_none()
                    && store.turn_originates_from_schedule(&thread.id, &turn_id)?;
                (suppressed, turn_pin, legacy_scheduled)
            };
            let mut detail = self
                .thread(&thread.id)?
                .ok_or_else(|| Error::NotFound(thread.id.clone()))?;
            if let Some(last) = detail.turns.last_mut() {
                last.cause = Some(cause.into());
            }
            let schedule_domain_mismatch = match turn_pin {
                Some(expected_domain) => {
                    let shell = self.execution_shell()?;
                    !shell
                        .threads
                        .iter()
                        .find(|t| t.id == thread.id)
                        .filter(|t| !t.archived)
                        .is_some_and(|t| {
                            agent_tools::thread_domain_id(&shell, t)
                                .is_ok_and(|cur| cur == expected_domain.as_deref())
                        })
                }
                None => legacy_scheduled,
            };
            let resume =
                !suppressed && !schedule_domain_mismatch && continuation_allowed(&detail, now_ms());
            let end_cause = if suppressed {
                "cancelled"
            } else if schedule_domain_mismatch {
                "domain_changed"
            } else if resume {
                cause
            } else {
                "restart_limit"
            };
            let end_error = if schedule_domain_mismatch {
                Some("Scheduled turn cancelled: thread authorization domain changed".into())
            } else if !suppressed && !resume {
                Some("Too many server restarts to continue".into())
            } else {
                None
            };
            self.inner.append(vec![Event::TurnEnded {
                thread_id: thread.id.clone(),
                turn_id: turn_id.clone(),
                outcome: Outcome::Interrupted,
                cause: Some(end_cause.into()),
                error: end_error,
                cost_usd: None,
            }])?;
            if resume {
                // If the cut-short turn produced provider output, ask the resumed session to
                // continue. If it never produced any provider output (e.g. graceful shutdown hit
                // during provider startup before `session.send`), replay the original prompt and
                // sender provenance so the work is not lost.
                let has_provider_output = detail
                    .items
                    .iter()
                    .any(|i| i.turn_id == turn_id && i.kind != nc_protocol::ItemKind::UserText);
                let (resume_prompt, resume_sender) = if has_provider_output {
                    (CONTINUE_PROMPT.to_owned(), None)
                } else if let Some(user_item) = detail
                    .items
                    .iter()
                    .find(|i| i.turn_id == turn_id && i.kind == nc_protocol::ItemKind::UserText)
                {
                    (user_item.text.clone(), user_item.sender.clone())
                } else {
                    (CONTINUE_PROMPT.to_owned(), None)
                };
                tracing::info!(thread = %thread.id, turn = %turn_id, "continuing a turn cut short by the restart");
                if let Err(e) = self
                    .start_turn_from(
                        &thread.id,
                        &resume_prompt,
                        Some(turn_id),
                        resume_sender,
                        None,
                        None,
                    )
                    .await
                {
                    tracing::warn!(thread = %thread.id, error = %e, "could not continue");
                }
            } else if suppressed {
                tracing::info!(thread = %thread.id, turn = %turn_id, "not continuing: child task was cancelled before restart");
            } else {
                tracing::warn!(thread = %thread.id, "not continuing: too many restarts in a row");
            }
        }
        self.recover_admissions()?;
        // Messages queued before the stop still get their turn, and the scheduler starts only
        // now that startup declarative config and interrupted-turn recovery have completed.
        for thread in self.shell()?.threads {
            let _ = self.inner.idle.send(thread.id);
        }
        self.start_scheduler();
        self.inner.schedule_wake.notify_one();
        Ok(())
    }

    /// A graceful stop: close every provider session and leave running turns as they are, for
    /// the next start to continue without counting it as a crash.
    pub async fn shutdown(&self) {
        self.inner.shutting_down.store(true, Ordering::SeqCst);
        self.inner.schedule_wake.notify_one();
        if let Err(e) = std::fs::write(self.inner.cfg.home.join(CLEAN_SHUTDOWN), b"") {
            tracing::warn!(error = %e, "could not mark the shutdown as clean");
        }
        let runs: Vec<_> = self
            .inner
            .runs
            .lock()
            .unwrap()
            .drain()
            .map(|(_, s)| s)
            .collect();
        self.inner.session_devshell_fp.lock().unwrap().clear();
        self.inner.session_mcp_renew.lock().unwrap().clear();
        for r in runs {
            r.session.close().await;
        }
        self.inner.secret_waiters.lock().unwrap().clear();
        self.inner.approval_waiters.lock().unwrap().clear();
        self.close_all_terminals().await;
    }

    /// Direct access to the store, for the server's own tables (enrollments, devices).
    pub fn with_store<T>(&self, f: impl FnOnce(&Store) -> T) -> T {
        f(&self.inner.store.lock().unwrap())
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Push> {
        self.inner.pushes.subscribe()
    }

    pub fn shell(&self) -> Result<Shell> {
        Ok(self.inner.store.lock().unwrap().shell()?)
    }

    pub fn thread(&self, id: &str) -> Result<Option<ThreadDetail>> {
        Ok(self.inner.store.lock().unwrap().thread(id)?)
    }

    pub fn events_after(
        &self,
        seq: u64,
        thread_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<Stored>> {
        Ok(self
            .inner
            .store
            .lock()
            .unwrap()
            .events_after(seq, thread_id, limit)?)
    }

    pub fn add_project(&self, path: &Path, name: &str) -> Result<String> {
        if !path.is_absolute() || !path.is_dir() {
            return Err(Error::NotFound(format!("directory {}", path.display())));
        }
        let id = new_id();
        self.inner.append(vec![Event::ProjectAdded {
            project_id: id.clone(),
            path: path.to_string_lossy().into_owned(),
            name: name.to_owned(),
        }])?;
        Ok(id)
    }

    /// Whether Settings (domains, accounts) are managed declaratively by `nix3code.server.v1`.
    pub fn is_managed(&self) -> bool {
        self.inner.managed.load(Ordering::Relaxed)
    }

    /// Mark whether Settings are managed declaratively.
    pub fn set_managed(&self, managed: bool) {
        self.inner.managed.store(managed, Ordering::Relaxed);
    }

    /// What this server can run: each provider and the models its pinned CLI offers.
    pub fn catalog(&self) -> ops::CatalogReply {
        let slots = self.inner.subscriptions.lock().unwrap();
        ops::CatalogReply {
            subscription_ids: slots.as_ref().map(|s| s.keys().cloned().collect()),
            host: hostname(),
            confinement: self.confinement_label().to_owned(),
            managed: self.is_managed(),
            providers: self
                .inner
                .providers
                .iter()
                .map(|p| ops::Provider {
                    kind: p.kind().to_owned(),
                    name: p.name().to_owned(),
                    default_model: p.default_model().to_owned(),
                    models: p
                        .models()
                        .into_iter()
                        .map(|m| ops::Model {
                            id: m.id,
                            name: m.name,
                            description: m.description,
                            supports_auto_mode: m.supports_auto_mode,
                        })
                        .collect(),
                })
                .collect(),
        }
    }
}

/// Whether the turn just cut short may be continued: not if crashes have already cut short
/// `MAX_CONTINUATIONS` continuations in a row within the window. Turns cut by a graceful
/// shutdown are part of the chain but don't count toward it.
pub(crate) fn continuation_allowed(detail: &ThreadDetail, now: i64) -> bool {
    let mut crashes = 0;
    let mut turn = detail.turns.last();
    while let Some(t) = turn {
        let Some(prev) = &t.continues else { break };
        if now - t.started_at > CONTINUATION_WINDOW_MS {
            break;
        }
        if t.cause.as_deref() != Some("server_shutdown") {
            crashes += 1;
        }
        turn = detail.turns.iter().find(|x| &x.id == prev);
    }
    crashes < MAX_CONTINUATIONS
}

impl Inner {
    pub(super) fn provider(&self, kind: &str) -> Result<Arc<dyn Provider>> {
        self.providers
            .iter()
            .find(|p| p.kind() == kind)
            .cloned()
            .ok_or_else(|| Error::Invalid(format!("unknown provider {kind}")))
    }

    pub(super) fn thread_op_lock(&self, thread_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.thread_ops
            .lock()
            .unwrap()
            .entry(thread_id.to_owned())
            .or_default()
            .clone()
    }

    /// Append and publish, in log order.
    pub(super) fn append(&self, events: Vec<Event>) -> Result<u64> {
        self.append_intake(events, None)
    }

    fn append_intake(&self, events: Vec<Event>, request_id: Option<&str>) -> Result<u64> {
        self.append_locked(&mut self.store.lock().unwrap(), events, request_id)
    }

    fn append_locked(
        &self,
        store: &mut Store,
        events: Vec<Event>,
        request_id: Option<&str>,
    ) -> Result<u64> {
        self.append_locked_with_suppress(store, events, request_id, Vec::new())
    }

    fn append_locked_with_suppress(
        &self,
        store: &mut Store,
        mut events: Vec<Event>,
        request_id: Option<&str>,
        suppress_turns: Vec<(String, String)>,
    ) -> Result<u64> {
        let at = now_ms();
        // If promoting a queued message that originated from a scheduled task, revalidate its
        // pinned authorization domain atomically under the store lock before committing the turn.
        // Legacy unpinned scheduled queue entries (from pre-migration-20 databases) also fail closed.
        // On mismatch, drop the stale queued prompt so it never runs under new authority and does
        // not block subsequent queued messages.
        if let [
            Event::TurnStarted {
                thread_id, sender, ..
            },
            ..,
            Event::MessageUnqueued {
                message_id,
                started_turn: Some(_),
                ..
            },
        ] = events.as_slice()
        {
            let is_scheduled_sender = matches!(
                sender,
                Some(nc_protocol::Sender::Agent { thread_id: s_tid, title })
                    if s_tid == thread_id && title == "Scheduled task"
            );
            let pin_check = match store.queued_schedule_pin(message_id)? {
                Some(expected_domain) => {
                    let shell = self.restrict_subscriptions(store.shell()?);
                    let ok = shell
                        .threads
                        .iter()
                        .find(|t| t.id == *thread_id)
                        .filter(|t| !t.archived)
                        .is_some_and(|t| {
                            agent_tools::thread_domain_id(&shell, t)
                                .is_ok_and(|cur| cur == expected_domain.as_deref())
                        });
                    if ok {
                        Ok(())
                    } else {
                        Err("scheduled prompt dropped: thread authorization domain changed")
                    }
                }
                None if is_scheduled_sender
                    && store
                        .thread(thread_id)?
                        .is_some_and(|d| d.queued.iter().any(|q| q.id == *message_id)) =>
                {
                    Err("scheduled prompt dropped: missing domain pin")
                }
                None => Ok(()),
            };
            if let Err(reason) = pin_check {
                let drop_event = Event::MessageUnqueued {
                    thread_id: thread_id.clone(),
                    message_id: message_id.clone(),
                    started_turn: None,
                };
                let seq = store.append_with_receipt_and_wakeup(
                    at,
                    std::slice::from_ref(&drop_event),
                    None,
                    &nc_store::WakeupCommit::default(),
                )?;
                let _ = self.pushes.send(Push::Event(Stored {
                    seq,
                    at,
                    event: drop_event,
                }));
                return Err(Error::Invalid(reason.into()));
            }
        }
        // Similarly, if continuing a restart-interrupted scheduled turn, revalidate its persisted
        // turn domain pin atomically under the store lock before committing the continuation turn.
        if let [
            Event::TurnStarted {
                thread_id,
                continues: Some(prev_turn_id),
                sender,
                ..
            },
            ..,
        ] = events.as_slice()
        {
            let is_scheduled_sender = matches!(
                sender,
                Some(nc_protocol::Sender::Agent { thread_id: s_tid, title })
                    if s_tid == thread_id && title == "Scheduled task"
            );
            let pin_check = match store.turn_schedule_pin(prev_turn_id)? {
                Some(expected_domain) => {
                    let shell = self.restrict_subscriptions(store.shell()?);
                    let ok = shell
                        .threads
                        .iter()
                        .find(|t| t.id == *thread_id)
                        .filter(|t| !t.archived)
                        .is_some_and(|t| {
                            agent_tools::thread_domain_id(&shell, t)
                                .is_ok_and(|cur| cur == expected_domain.as_deref())
                        });
                    if ok {
                        Ok(())
                    } else {
                        Err(
                            "scheduled turn continuation refused: thread authorization domain changed",
                        )
                    }
                }
                None if is_scheduled_sender
                    || store.turn_originates_from_schedule(thread_id, prev_turn_id)? =>
                {
                    Err("scheduled turn continuation refused: missing domain pin")
                }
                None => Ok(()),
            };
            if let Err(reason) = pin_check {
                let _ = store.clear_turn_schedule_pin(prev_turn_id);
                return Err(Error::Invalid(reason.into()));
            }
        }
        let mut wakeup = nc_store::WakeupCommit {
            suppress_turns,
            ..Default::default()
        };
        match events.as_slice() {
            // A genuine human turn start or promotion (not a restart continuation or provider
            // background turn) resets the thread's active hop counter to 0. Queued human messages
            // wait until promotion so they never prematurely erase an active agent turn's hop,
            // and later queued agent messages carry their own per-message hop until promoted.
            [
                Event::TurnStarted {
                    thread_id,
                    continues: None,
                    origin: None,
                    sender: None,
                    ..
                },
                ..,
            ] => {
                wakeup.reset_hops.push(thread_id.clone());
            }
            // Promoting a queued agent message applies its intake-recorded hop depth monotonically
            // without charging a second wakeup event (and without downgrading a newer higher-depth
            // queued intake). System admission reports have no queued hop row, so promoting them
            // leaves the thread's current hop unchanged.
            [
                Event::TurnStarted {
                    thread_id,
                    sender: Some(nc_protocol::Sender::Agent { .. }),
                    ..
                },
                ..,
                Event::MessageUnqueued {
                    message_id,
                    started_turn: Some(_),
                    ..
                },
            ] => {
                if let Some(hop) = store.queued_wakeup_hop(message_id)? {
                    wakeup.raise_hops.push((thread_id.clone(), hop));
                }
            }
            _ => {}
        }
        match self.intake_wakeup(store, &events, at)? {
            Some(agent_tools::IntakeWakeup::Started { thread_id, hop }) => {
                wakeup.wakeups.push((thread_id, hop));
            }
            Some(agent_tools::IntakeWakeup::Queued {
                thread_id,
                message_id,
                hop,
            }) => {
                wakeup.queued_wakeups.push((thread_id, message_id, hop));
            }
            None => {}
        }
        let mut ended = Vec::new();
        for i in 0..events.len() {
            let Event::TurnEnded {
                thread_id,
                turn_id,
                cause,
                ..
            } = &events[i]
            else {
                continue;
            };
            wakeup.clear_suppressed.push(turn_id.clone());
            // Recovery starts a continuation and drains queues itself. Do not
            // report that interruption as the child's final result.
            let wake = !matches!(cause.as_deref(), Some("server_restart" | "server_shutdown"));
            let notice = if wake {
                self.completion_notice(store, &events[i], at, &wakeup)?
            } else {
                None
            };
            let parent = notice.as_ref().and_then(|(event, hop)| match event {
                Event::MessageQueued {
                    thread_id,
                    message_id,
                    ..
                } => Some((thread_id.clone(), message_id.clone(), *hop)),
                _ => None,
            });
            if let Some((ref target, ref message_id, hop)) = parent {
                wakeup
                    .queued_wakeups
                    .push((target.clone(), message_id.clone(), hop));
            }
            ended.push(Ended {
                thread_id: thread_id.clone(),
                turn_id: turn_id.clone(),
                wake,
                parent: parent.map(|(target, _, hop)| (target, hop)),
            });
            if let Some((event, _)) = notice {
                events.push(event);
            }
        }
        if !wakeup.wakeups.is_empty() || !wakeup.queued_wakeups.is_empty() {
            wakeup.prune_before_ms = Some(at.saturating_sub(agent_tools::WAKEUP_WINDOW_MS));
        }
        let last = store.append_with_receipt_and_wakeup(at, &events, request_id, &wakeup)?;
        let first = last + 1 - events.len() as u64;
        for end in ended {
            let prefix = format!("{}/", end.turn_id);
            self.secret_waiters
                .lock()
                .unwrap()
                .retain(|id, _| !id.starts_with(&prefix));
            let _ = self.ended.send(end);
        }
        for (i, event) in events.into_iter().enumerate() {
            let _ = self.pushes.send(Push::Event(Stored {
                seq: first + i as u64,
                at,
                event,
            }));
        }
        Ok(last)
    }

    pub(super) fn active_turn(&self, thread_id: &str) -> Option<String> {
        self.store
            .lock()
            .unwrap()
            .thread(thread_id)
            .ok()
            .flatten()
            .and_then(|d| d.thread.active_turn_id)
    }
}

/// What this server calls itself: `NIX3CODE_HOST_NAME`, or the machine's host name.
fn hostname() -> String {
    if let Ok(name) = std::env::var("NIX3CODE_HOST_NAME")
        && !name.is_empty()
    {
        return name;
    }
    let mut buf = [0u8; 256];
    // SAFETY: the buffer is valid for its length; gethostname writes a NUL-terminated name.
    #[allow(unsafe_code)]
    let ok = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } == 0;
    let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
    let name = String::from_utf8_lossy(&buf[..end]).into_owned();
    if ok && !name.is_empty() {
        name.trim_end_matches(".local").to_owned()
    } else {
        "server".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nc_protocol::{Thread, ThreadStatus, Turn, TurnStatus};

    fn detail(turns: &[(Option<&str>, i64)]) -> ThreadDetail {
        let turns = turns
            .iter()
            .enumerate()
            .map(|(i, (continues, started_at))| Turn {
                id: format!("t{i}"),
                ordinal: i as u32 + 1,
                status: TurnStatus::Interrupted,
                continues: continues.map(str::to_owned),
                origin: None,
                sender: None,
                cause: Some("server_restart".into()),
                error: None,
                cost_usd: None,
                started_at: *started_at,
                ended_at: None,
                checkpoint: None,
                rolled_back: false,
            })
            .collect();
        let thread = Thread {
            id: "th".into(),
            project_id: "p".into(),
            account_id: "a".into(),
            title: String::new(),
            model: "haiku".into(),
            permission_mode: "default".into(),
            provider_session_id: "s".into(),
            add_dirs: vec![],
            worktree: None,
            parent_thread_id: None,
            pinned: false,
            archived: false,
            status: ThreadStatus::Idle,
            active_turn_id: None,
            pending_requests: 0,
            last_seq: 0,
            created_at: 0,
            updated_at: 0,
        };
        ThreadDetail {
            thread,
            turns,
            items: vec![],
            requests: vec![],
            queued: vec![],
        }
    }

    #[test]
    fn continuations_are_capped_within_the_window() {
        let now = 10 * 60 * 1000;
        let recent = now - 1000;
        assert!(continuation_allowed(&detail(&[(None, recent)]), now));
        assert!(continuation_allowed(
            &detail(&[(None, recent), (Some("t0"), recent), (Some("t1"), recent)]),
            now
        ));
        // Three continuations in a row: stop.
        let three = [
            (None, recent),
            (Some("t0"), recent),
            (Some("t1"), recent),
            (Some("t2"), recent),
        ];
        assert!(!continuation_allowed(&detail(&three), now));
        // Continuations cut by graceful shutdowns don't count.
        let mut d = detail(&three);
        for t in &mut d.turns {
            t.cause = Some("server_shutdown".into());
        }
        assert!(continuation_allowed(&d, now));
        // The same chain, but the older continuations fell out of the window.
        let old = now - CONTINUATION_WINDOW_MS - 1;
        let spread = [
            (None, old),
            (Some("t0"), old),
            (Some("t1"), recent),
            (Some("t2"), recent),
        ];
        assert!(continuation_allowed(&detail(&spread), now));
    }
}
