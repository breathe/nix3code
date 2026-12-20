//! Orchestration: commands become events in the store, and each thread with a live provider
//! process has a pump that turns the adapter's events into more of them.
//!
//! The store is the source of truth. A restart finds the turns still marked running, ends them
//! as interrupted by the restart, and continues each one in a new turn that resumes the
//! provider session, at most three times in a row within five minutes.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use nc_agent::{
    AgentSession, AuthStatus, Block, BlockKey, BoxFuture, Decision, DeltaKind, LoginHandle,
    ModelInfo, Provider, StartRequest, StartedSession, Transport,
};
use nc_claude::{Session, SpawnConfig, Start};
use nc_protocol::{
    Checkpoint, Delta, Event, ItemKind, Outcome, Resolution, Shell, Stored, Thread, ThreadDetail,
    ToolCall, Worktree, wire::ops,
};
use nc_store::Store;
use tokio::process::Command;
use tokio::sync::{broadcast, mpsc};

/// Sent as the user message of a turn that continues one cut short by a restart.
pub const CONTINUE_PROMPT: &str = "Continue where you left off. Your last turn was cut short, so a command or other action it started may have finished or may still be running. Before you repeat one that changes state, confirm it did not take effect and is not still running; if you cannot tell, say so instead of repeating it.";

/// At most this many continuations in a row...
const MAX_CONTINUATIONS: usize = 3;
/// ...counting only those started within this window.
const CONTINUATION_WINDOW_MS: i64 = 5 * 60 * 1000;
/// How often streamed text is written to the log.
const FLUSH_EVERY: Duration = Duration::from_millis(100);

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

const AUTH_TIMEOUT: Duration = Duration::from_secs(30);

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
                child,
                stdin,
                _stdout: lines,
            })
        })
    }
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

/// What subscribers receive: logged events, and streamed text ahead of the log.
#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum Push {
    Event(Stored),
    Delta(Delta),
}

#[derive(Clone)]
pub struct Engine {
    inner: Arc<Inner>,
}

struct Inner {
    cfg: Config,
    providers: Vec<Arc<dyn Provider>>,
    store: Mutex<Store>,
    /// Events and deltas on one channel, so every subscriber sees them in the order they happened.
    pushes: broadcast::Sender<Push>,
    /// Live provider sessions, by thread.
    runs: Mutex<HashMap<String, Arc<dyn AgentSession>>>,
    /// Set by a graceful shutdown: provider exits are expected, not failures.
    shutting_down: AtomicBool,
    /// Sign-ins in progress, by account.
    logins: tokio::sync::Mutex<HashMap<String, LoginHandle>>,
    /// Threads that may have gone idle with messages queued; the queue runner reads this.
    idle: mpsc::UnboundedSender<String>,
    git: crate::git::Git,
    /// Each running turn's snapshot from when it started, by turn.
    before: Mutex<HashMap<String, String>>,
    /// Turns that ended: (thread, turn, whether the queue should then run). Each is
    /// snapshotted before the thread's next queued message starts.
    ended: mpsc::UnboundedSender<(String, String, bool)>,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

impl Engine {
    /// Open the store under `cfg.home` with a single Claude provider backed by `launcher`.
    /// Call [`Engine::recover`] next. Needs a tokio runtime: it starts the task that runs
    /// queued messages.
    pub fn open(cfg: Config, launcher: Arc<dyn Launcher>) -> Result<Engine> {
        let claude: Arc<dyn Provider> = Arc::new(LauncherClaudeProvider {
            cfg: cfg.clone(),
            launcher,
        });
        Self::open_with_providers(cfg, vec![claude])
    }

    /// Open the store under `cfg.home` with the given set of coding-agent providers.
    /// Call [`Engine::recover`] next. Needs a tokio runtime.
    pub fn open_with_providers(cfg: Config, providers: Vec<Arc<dyn Provider>>) -> Result<Engine> {
        std::fs::create_dir_all(&cfg.home)?;
        let store = Store::open(&cfg.home.join("state.sqlite"))?;
        write_shims(&cfg.home)?;
        let (idle, mut went_idle) = mpsc::unbounded_channel::<String>();
        let (ended, mut turns_ended) = mpsc::unbounded_channel::<(String, String, bool)>();
        let git = crate::git::Git::new(cfg.git.clone(), cfg.home.join("tmp"));
        let engine = Engine {
            inner: Arc::new(Inner {
                cfg,
                providers,
                store: Mutex::new(store),
                pushes: broadcast::channel(8192).0,
                runs: Mutex::default(),
                shutting_down: AtomicBool::new(false),
                logins: tokio::sync::Mutex::default(),
                idle,
                git,
                before: Mutex::default(),
                ended,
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
            while let Some((thread_id, turn_id, wake)) = turns_ended.recv().await {
                let Some(inner) = weak.upgrade() else { break };
                tokio::spawn(async move {
                    let captured = inner.clone();
                    let (t, u) = (thread_id.clone(), turn_id.clone());
                    let _ =
                        tokio::task::spawn_blocking(move || checkpoint_after(&captured, &t, &u))
                            .await;
                    if wake {
                        let _ = inner.idle.send(thread_id);
                    }
                });
            }
        });
        Ok(engine)
    }

    /// End the turns a previous process left running, and continue them where allowed.
    pub async fn recover(&self) -> Result<()> {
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
            self.inner.append(vec![Event::TurnEnded {
                thread_id: thread.id.clone(),
                turn_id: turn_id.clone(),
                outcome: Outcome::Interrupted,
                cause: Some(cause.into()),
                error: None,
                cost_usd: None,
            }])?;
            let detail = self
                .thread(&thread.id)?
                .ok_or_else(|| Error::NotFound(thread.id.clone()))?;
            if continuation_allowed(&detail, now_ms()) {
                tracing::info!(thread = %thread.id, turn = %turn_id, "continuing a turn cut short by the restart");
                if let Err(e) = self
                    .start_turn(&thread.id, CONTINUE_PROMPT, Some(turn_id))
                    .await
                {
                    tracing::warn!(thread = %thread.id, error = %e, "could not continue");
                }
            } else {
                tracing::warn!(thread = %thread.id, "not continuing: too many restarts in a row");
            }
        }
        // Messages queued before the stop still get their turn.
        for thread in self.shell()?.threads {
            let _ = self.inner.idle.send(thread.id);
        }
        Ok(())
    }

    /// A graceful stop: close every provider session and leave running turns as they are, for
    /// the next start to continue without counting it as a crash.
    pub async fn shutdown(&self) {
        self.inner.shutting_down.store(true, Ordering::SeqCst);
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
        for s in runs {
            s.close().await;
        }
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

    /// What this server can run: each provider and the models its pinned CLI offers.
    pub fn catalog(&self) -> ops::CatalogReply {
        ops::CatalogReply {
            host: hostname(),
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
                        })
                        .collect(),
                })
                .collect(),
        }
    }

    /// The directories inside `path` (the home directory when `None`).
    pub fn list_dir(&self, path: Option<&Path>) -> Result<ops::DirListing> {
        let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| "/".into()));
        // `~` is how the apps show the home directory, so accept it back.
        let expanded = path.and_then(|p| p.strip_prefix("~").ok()).map(|rest| {
            home.components()
                .chain(rest.components())
                .collect::<PathBuf>()
        });
        let path = expanded.as_deref().or(path).unwrap_or(&home);
        if !path.is_absolute() {
            return Err(Error::NotFound(format!(
                "absolute path, got {}",
                path.display()
            )));
        }
        let mut dirs: Vec<String> = std::fs::read_dir(path)
            .map_err(|e| Error::NotFound(format!("directory {}: {e}", path.display())))?
            .filter_map(|e| e.ok())
            // Follows symlinks, so a linked directory can be chosen too.
            .filter(|e| e.path().is_dir())
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| !n.starts_with('.'))
            .collect();
        dirs.sort_by_key(|n| n.to_lowercase());
        Ok(ops::DirListing {
            path: path.to_string_lossy().into_owned(),
            parent: path.parent().map(|p| p.to_string_lossy().into_owned()),
            home: home.to_string_lossy().into_owned(),
            dirs,
        })
    }

    /// Search files inside `path` (gitignore-aware inside git checkouts) matching `query`.
    pub async fn search_files(
        &self,
        path: &Path,
        query: &str,
        limit: Option<u32>,
    ) -> Result<ops::FileSearchReply> {
        if !path.is_absolute() || !path.is_dir() {
            return Err(Error::NotFound(format!("directory {}", path.display())));
        }
        let inner = self.inner.clone();
        let dir = path.to_path_buf();
        let query = query.to_owned();
        let limit = limit.unwrap_or(30).clamp(1, 100) as usize;
        let files = tokio::task::spawn_blocking(move || -> Result<Vec<String>> {
            let mut candidates = match inner.git.list_files(&dir) {
                Ok(Some(files)) => files,
                _ => walk_files(&dir, 10_000),
            };
            let q = query.trim().to_lowercase();
            if q.is_empty() {
                candidates.sort();
                candidates.truncate(limit);
                return Ok(candidates);
            }
            let tokens: Vec<&str> = q.split_whitespace().collect();
            let mut scored: Vec<(i32, String)> = candidates
                .into_iter()
                .filter_map(|p| score_path(&p, &tokens).map(|score| (score, p)))
                .collect();
            scored.sort_by(|(sa, pa), (sb, pb)| sb.cmp(sa).then_with(|| pa.cmp(pb)));
            scored.truncate(limit);
            Ok(scored.into_iter().map(|(_, p)| p).collect())
        })
        .await
        .map_err(|e| Error::Invalid(e.to_string()))??;
        Ok(ops::FileSearchReply { files })
    }

    /// Read a bounded line range of a file on the server.
    pub fn read_file(
        &self,
        path: &Path,
        start_line: Option<u32>,
        end_line: Option<u32>,
    ) -> Result<ops::FileReadReply> {
        if !path.is_absolute() || !path.is_file() {
            return Err(Error::NotFound(format!("file {}", path.display())));
        }
        const MAX_RAW_BYTES: usize = 2 * 1024 * 1024;
        const MAX_OUT_BYTES: usize = 256 * 1024;
        const MAX_LINES: u32 = 500;
        let meta = std::fs::metadata(path)?;
        let raw_truncated = meta.len() as usize > MAX_RAW_BYTES;
        let bytes = {
            use std::io::Read as _;
            let mut f = std::fs::File::open(path)?;
            let mut buf = Vec::with_capacity((meta.len() as usize).min(MAX_RAW_BYTES));
            f.by_ref()
                .take(MAX_RAW_BYTES as u64)
                .read_to_end(&mut buf)?;
            buf
        };
        let probe = &bytes[..bytes.len().min(8192)];
        if probe.contains(&0) {
            return Ok(ops::FileReadReply {
                path: path.to_string_lossy().into_owned(),
                content: String::new(),
                total_lines: 0,
                start_line: 1,
                end_line: 0,
                truncated: false,
                binary: true,
            });
        }
        let text = String::from_utf8_lossy(&bytes);
        let all_lines: Vec<&str> = text.lines().collect();
        let total_lines = all_lines.len() as u32;
        let start = start_line.unwrap_or(1).max(1);
        let wanted_end = end_line
            .unwrap_or_else(|| start.saturating_add(199))
            .min(start.saturating_add(MAX_LINES - 1));
        let end = wanted_end.min(total_lines);
        let mut content = String::new();
        let mut actual_end = start.saturating_sub(1);
        let mut truncated = raw_truncated || end < total_lines;
        if start <= total_lines && start <= end {
            for (idx, line) in all_lines[(start - 1) as usize..end as usize]
                .iter()
                .enumerate()
            {
                if !content.is_empty() && content.len() + line.len() + 1 > MAX_OUT_BYTES {
                    truncated = true;
                    break;
                }
                if !content.is_empty() {
                    content.push('\n');
                }
                content.push_str(line);
                actual_end = start + idx as u32;
            }
        }
        Ok(ops::FileReadReply {
            path: path.to_string_lossy().into_owned(),
            content,
            total_lines,
            start_line: start,
            end_line: actual_end,
            truncated,
            binary: false,
        })
    }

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
        if text.trim().is_empty() {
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
        let title = title_of(text);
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
        let turn_id = self.send(&thread_id, text).await?;
        Ok((thread_id, turn_id))
    }

    /// Add a Claude account. Its directory defaults to `<home>/accounts/<id>`; an existing one
    /// (already signed in) can be adopted instead.
    pub fn add_account(&self, label: &str, config_dir: Option<PathBuf>) -> Result<String> {
        self.add_account_for("claude", label, config_dir, None)
    }

    /// The same, with the authorization domain the login starts in.
    pub fn add_account_in(
        &self,
        label: &str,
        config_dir: Option<PathBuf>,
        domain_id: Option<&str>,
    ) -> Result<String> {
        self.add_account_for("claude", label, config_dir, domain_id)
    }

    /// Add a provider login. `provider` is the provider kind from [`Engine::catalog`]
    /// (`"claude"`, `"antigravity"`, ...).
    pub fn add_account_for(
        &self,
        provider: &str,
        label: &str,
        config_dir: Option<PathBuf>,
        domain_id: Option<&str>,
    ) -> Result<String> {
        let prov = self.inner.provider(provider)?;
        if let Some(d) = domain_id {
            self.domain(d)?;
        }
        let label = label.trim();
        if label.is_empty() {
            return Err(Error::Invalid("a login needs a name".into()));
        }
        // A provider and a login name identify an account: "Claude (work)".
        if self
            .shell()?
            .accounts
            .iter()
            .any(|a| a.provider == prov.kind() && a.label == label)
        {
            return Err(Error::Invalid(format!(
                "a {} login named {label} already exists",
                prov.name()
            )));
        }
        let id = new_id();
        let dir = config_dir.unwrap_or_else(|| self.inner.cfg.home.join("accounts").join(&id));
        if !dir.is_absolute() {
            return Err(Error::NotFound(format!(
                "absolute directory, got {}",
                dir.display()
            )));
        }
        std::fs::create_dir_all(&dir)?;
        let mut events = vec![Event::AccountAdded {
            account_id: id.clone(),
            provider: prov.kind().to_owned(),
            label: label.to_owned(),
            config_dir: dir.to_string_lossy().into_owned(),
        }];
        if let Some(d) = domain_id {
            events.push(Event::AccountAssigned {
                account_id: id.clone(),
                domain_id: Some(d.to_owned()),
            });
        }
        self.inner.append(events)?;
        Ok(id)
    }

    fn domain(&self, id: &str) -> Result<nc_protocol::Domain> {
        self.shell()?
            .domains
            .into_iter()
            .find(|d| d.id == id)
            .ok_or_else(|| Error::NotFound(format!("domain {id}")))
    }

    /// Put a login in a domain, or take it out of every one. Its threads keep the login, and
    /// no longer run if their directory is in another domain.
    pub fn assign_account(&self, account_id: &str, domain_id: Option<&str>) -> Result<()> {
        self.account(account_id)?;
        if let Some(d) = domain_id {
            self.domain(d)?;
        }
        self.inner.append(vec![Event::AccountAssigned {
            account_id: account_id.to_owned(),
            domain_id: domain_id.map(str::to_owned),
        }])?;
        Ok(())
    }

    /// Add an authorization domain, or replace one whole.
    pub fn set_domain(
        &self,
        domain_id: Option<&str>,
        name: &str,
        roots: &[String],
        authorities: &[nc_protocol::DomainAuthority],
    ) -> Result<String> {
        let name = name.trim();
        if name.is_empty() {
            return Err(Error::Invalid("a domain needs a name".into()));
        }
        let shell = self.shell()?;
        if let Some(id) = domain_id {
            self.domain(id)?;
        }
        let others = || {
            shell
                .domains
                .iter()
                .filter(|d| Some(d.id.as_str()) != domain_id)
        };
        if others().any(|d| d.name == name) {
            return Err(Error::Invalid(format!(
                "a domain named {name} already exists"
            )));
        }
        let mut seen = Vec::new();
        for root in roots {
            let path = Path::new(root);
            if !path.is_absolute() || !path.is_dir() {
                return Err(Error::NotFound(format!("directory {root}")));
            }
            if let Some(d) = others().find(|d| d.roots.contains(root)) {
                return Err(Error::Invalid(format!(
                    "{root} already belongs to {}",
                    d.name
                )));
            }
            if !seen.contains(root) {
                seen.push(root.clone());
            }
        }
        // Whether the machine has an authority is not asked here: a domain may name one
        // before the machine is given it.
        let mut named: Vec<nc_protocol::DomainAuthority> = Vec::new();
        for authority in authorities {
            let a = nc_protocol::DomainAuthority {
                name: authority.name.trim().to_owned(),
                family: authority.family.clone(),
            };
            if a.name.is_empty() {
                return Err(Error::Invalid("an authority needs a name".into()));
            }
            if crate::domain::delivery(&a.family).is_none() {
                return Err(Error::Invalid(format!(
                    "{} is not a family of tools an authority can be for",
                    a.family
                )));
            }
            if named.iter().any(|n| n.name == a.name) {
                return Err(Error::Invalid(format!("{} is named twice", a.name)));
            }
            if named.iter().any(|n| n.family == a.family) {
                return Err(Error::Invalid(format!(
                    "two authorities are for {}; its tools take one",
                    a.family
                )));
            }
            named.push(a);
        }
        let id = domain_id.map(str::to_owned).unwrap_or_else(new_id);
        self.inner.append(vec![Event::DomainSet {
            domain_id: id.clone(),
            name: name.to_owned(),
            roots: seen,
            authorities: named,
        }])?;
        Ok(id)
    }

    /// Whether this server has each credential a domain's agents are given.
    pub fn check_domain(&self, domain_id: &str) -> Result<ops::DomainChecked> {
        Ok(crate::domain::check(
            &self.domain(domain_id)?,
            &self.inner.cfg.env,
        ))
    }

    /// A login runs only in directories of its own domain (a login in none, only in
    /// directories in none), so one party's work never runs under another's login.
    fn same_domain<'a>(
        shell: &'a Shell,
        account: &nc_protocol::Account,
        dirs: impl Iterator<Item = &'a str>,
    ) -> Result<Option<&'a nc_protocol::Domain>> {
        let name =
            |d: Option<&str>| match d.and_then(|id| shell.domains.iter().find(|x| x.id == id)) {
                Some(d) => format!("the {} domain", d.name),
                None => "no domain".to_owned(),
            };
        let mut found = None;
        for dir in dirs {
            let domain = shell.domain_of(dir);
            if domain.map(|d| d.id.as_str()) != account.domain_id.as_deref() {
                return Err(Error::Invalid(format!(
                    "{dir} is in {}, and the login {} is in {}",
                    name(domain.map(|d| d.id.as_str())),
                    account.label,
                    name(account.domain_id.as_deref()),
                )));
            }
            found = domain;
        }
        Ok(found)
    }

    fn account(&self, id: &str) -> Result<nc_protocol::Account> {
        self.shell()?
            .accounts
            .into_iter()
            .find(|a| a.id == id)
            .ok_or_else(|| Error::NotFound(format!("account {id}")))
    }

    /// Ask the provider whether a login is signed in, and record the answer if it changed.
    pub async fn check_account(&self, id: &str) -> Result<ops::LoginState> {
        let account = self.account(id)?;
        let known = ops::LoginState {
            signed_in: account.signed_in.unwrap_or(false),
            email: account.email.clone(),
        };
        let prov = self.inner.provider(&account.provider)?;
        let dir = Path::new(&account.config_dir);
        let Some(status) = prov
            .check_auth(dir, &self.inner.cfg.env)
            .await
            .map_err(|e| Error::Provider(e.to_string()))?
        else {
            return Ok(known);
        };
        let state = ops::LoginState {
            signed_in: status.signed_in,
            email: status.email,
        };
        if account.signed_in != Some(state.signed_in) || account.email != state.email {
            self.inner.append(vec![Event::AccountChecked {
                account_id: id.to_owned(),
                signed_in: state.signed_in,
                email: state.email.clone(),
            }])?;
        }
        Ok(state)
    }

    /// Check every login, in the background (at start).
    pub fn check_accounts(&self) {
        let Ok(shell) = self.shell() else { return };
        for account in shell.accounts {
            let engine = self.clone();
            tokio::spawn(async move {
                if let Err(e) = engine.check_account(&account.id).await {
                    tracing::warn!(error = %e, login = %account.label, "sign-in check failed");
                }
            });
        }
    }

    /// Start the provider's sign-in for a login and return the page to open. The process
    /// waits for the code that page ends with; see [`Engine::login_finish`].
    pub async fn login_start(&self, id: &str) -> Result<String> {
        let account = self.account(id)?;
        let prov = self.inner.provider(&account.provider)?;
        let dir = Path::new(&account.config_dir);
        let handle = prov
            .start_login(dir, &self.inner.cfg.env)
            .await
            .map_err(|e| Error::Provider(e.to_string()))?;
        let url = handle.url.clone();
        // Replacing an earlier attempt drops it, which kills its process.
        self.inner.logins.lock().await.insert(id.to_owned(), handle);
        Ok(url)
    }

    /// Give the waiting sign-in its code, let it finish, and say whether the login is now
    /// signed in.
    pub async fn login_finish(&self, id: &str, code: &str) -> Result<ops::LoginState> {
        use tokio::io::AsyncWriteExt as _;
        let login = self.inner.logins.lock().await.remove(id);
        let Some(mut login) = login else {
            return Err(Error::Invalid(
                "no sign-in is waiting for a code; start again".into(),
            ));
        };
        login
            .stdin
            .write_all(format!("{}\n", code.trim()).as_bytes())
            .await?;
        login.stdin.flush().await?;
        // It exits once it has stored the credentials (or refused the code).
        if tokio::time::timeout(AUTH_TIMEOUT, login.child.wait())
            .await
            .is_err()
        {
            let _ = login.child.kill().await;
        }
        self.check_account(id).await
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

    /// A worktree for a new thread, on a branch named from its title, from what the
    /// repository holding `dir` has checked out. Its `path` is `dir`'s place in it.
    async fn make_worktree(&self, dir: &Path, title: &str) -> Result<Worktree> {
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
    fn workdir(&self, thread: &Thread) -> Result<PathBuf> {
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
        if let Some(session) = session {
            session.close().await;
        }
        self.inner.append(vec![Event::ThreadDeleted {
            thread_id: thread_id.to_owned(),
        }])?;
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

    fn project_of(&self, thread: &Thread) -> Result<nc_protocol::Project> {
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
        if let Some(m) = permission_mode {
            validate_permission_mode(m)?;
        }
        let shell = self.shell()?;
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
        }])?;
        Ok(id)
    }

    /// Change a thread's permission/interaction mode (`"default"`, `"acceptEdits"`, `"plan"`).
    /// Closes any idle provider session so the next turn starts with the new mode.
    pub async fn set_thread_mode(&self, thread_id: &str, permission_mode: &str) -> Result<()> {
        validate_permission_mode(permission_mode)?;
        let detail = self
            .thread(thread_id)?
            .ok_or_else(|| Error::NotFound(format!("thread {thread_id}")))?;
        if detail.thread.active_turn_id.is_some() {
            return Err(Error::Busy(thread_id.to_owned()));
        }
        let session = self.inner.runs.lock().unwrap().remove(thread_id);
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
        let detail = self
            .thread(thread_id)?
            .ok_or_else(|| Error::NotFound(format!("thread {thread_id}")))?;
        if detail.thread.active_turn_id.is_none() && detail.queued.is_empty() {
            match self.start_turn(thread_id, text, None).await {
                // A turn began in between: queue behind it.
                Err(Error::Busy(_)) => {}
                other => return other,
            }
        }
        let message_id = new_id();
        self.inner.append(vec![Event::MessageQueued {
            thread_id: thread_id.to_owned(),
            message_id: message_id.clone(),
            text: text.to_owned(),
        }])?;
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
        let text = text.trim();
        if text.is_empty() {
            return Err(Error::Invalid("steering message cannot be empty".into()));
        }
        let detail = self
            .thread(thread_id)?
            .ok_or_else(|| Error::NotFound(format!("thread {thread_id}")))?;
        if detail.thread.active_turn_id.is_none() && detail.queued.is_empty() {
            return self.send(thread_id, text).await;
        }
        let message_id = new_id();
        self.inner.append(vec![
            Event::MessageQueued {
                thread_id: thread_id.to_owned(),
                message_id: message_id.clone(),
                text: text.to_owned(),
            },
            Event::MessageReordered {
                thread_id: thread_id.to_owned(),
                message_id: message_id.clone(),
                index: 0,
            },
        ])?;
        if detail.thread.active_turn_id.is_some() {
            let _ = self.interrupt(thread_id).await;
        } else {
            let _ = self.inner.idle.send(thread_id.to_owned());
        }
        Ok(message_id)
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
            thread_id: thread_id.to_owned(),
            message_id: message_id.to_owned(),
        }])?;
        Ok(())
    }

    /// If the thread is idle and has messages queued, start a turn with the oldest.
    async fn run_queue(&self, thread_id: &str) {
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
        // A turn that fails to start still shows the message, so it has left the queue.
        if let Err(Error::Busy(_)) = self.start_turn(thread_id, &next.text, None).await {
            return;
        }
        let _ = self.inner.append(vec![Event::MessageUnqueued {
            thread_id: thread_id.to_owned(),
            message_id: next.id.clone(),
        }]);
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

    async fn start_turn(
        &self,
        thread_id: &str,
        text: &str,
        continues: Option<String>,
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
        self.inner.append(vec![
            Event::TurnStarted {
                thread_id: thread_id.to_owned(),
                turn_id: turn_id.clone(),
                continues,
                origin: None,
            },
            Event::ItemStarted {
                thread_id: thread_id.to_owned(),
                turn_id: turn_id.clone(),
                item_id: user_item.clone(),
                kind: ItemKind::UserText,
                text: text.to_owned(),
                tool: None,
            },
            Event::ItemFinished {
                thread_id: thread_id.to_owned(),
                item_id: user_item,
                text: None,
                tool_input: None,
                aborted: false,
            },
        ])?;
        let sent = async {
            let session = self.ensure_session(&detail).await?;
            session
                .send(text)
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

    /// The thread's live session, starting (or resuming) one if needed.
    async fn ensure_session(&self, detail: &ThreadDetail) -> Result<Arc<dyn AgentSession>> {
        let thread = &detail.thread;
        let shell = self.shell()?;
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
        let prov = self.inner.provider(&account.provider)?;
        // Checked at every turn: a login or a directory may have changed domain since the
        // thread was made, and a session already running does not excuse it.
        let domain = Self::same_domain(
            &shell,
            account,
            std::iter::once(project.path.as_str())
                .chain(thread.add_dirs.iter().map(String::as_str)),
        )?;
        if let Some(s) = self.inner.runs.lock().unwrap().get(&thread.id) {
            return Ok(s.clone());
        }
        let crate::domain::Environment {
            env,
            given,
            missing,
            held,
        } = crate::domain::environment(domain, &self.inner.cfg.env);
        if let Some(domain) = domain {
            // Names and chains only; a credential's content is never read here.
            tracing::info!(thread = %thread.id, domain = %domain.name, ?given, ?missing, "the agent's authorities");
        }
        let permission_mode = if thread.permission_mode == "default" {
            self.inner.cfg.permission_mode.clone()
        } else {
            thread.permission_mode.clone()
        };
        let mut req = StartRequest {
            cwd: workdir(&shell, thread)?,
            add_dirs: thread.add_dirs.iter().map(PathBuf::from).collect(),
            config_dir: PathBuf::from(&account.config_dir),
            session_id: thread.provider_session_id.clone(),
            // `detail` was read before this turn started, so any turn in it reached the provider.
            resume: !detail.turns.is_empty(),
            model: thread.model.clone(),
            permission_mode,
            env,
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
        self.inner
            .runs
            .lock()
            .unwrap()
            .insert(thread.id.clone(), session.clone());
        tokio::spawn(pump(
            Arc::downgrade(&self.inner),
            thread.id.clone(),
            session.clone(),
            events,
            held,
        ));
        Ok(session)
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

/// Whether the turn just cut short may be continued: not if crashes have already cut short
/// `MAX_CONTINUATIONS` continuations in a row within the window. Turns cut by a graceful
/// shutdown are part of the chain but don't count toward it.
/// Where a thread's agent works: its worktree, or the project's directory.
fn workdir(shell: &Shell, thread: &Thread) -> Result<PathBuf> {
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
fn checkpoint_ref(thread_id: &str, turn_id: &str, when: &str) -> String {
    format!("refs/nix3code/checkpoints/{thread_id}/{turn_id}/{when}")
}

/// Snapshot an ended turn's working directory and record what the turn changed. A directory
/// in no git repository has nothing to record.
fn checkpoint_after(inner: &Inner, thread_id: &str, turn_id: &str) {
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
    fn provider(&self, kind: &str) -> Result<Arc<dyn Provider>> {
        self.providers
            .iter()
            .find(|p| p.kind() == kind)
            .cloned()
            .ok_or_else(|| Error::Invalid(format!("unknown provider {kind}")))
    }

    /// Append and publish, in log order.
    fn append(&self, events: Vec<Event>) -> Result<u64> {
        let at = now_ms();
        let mut store = self.store.lock().unwrap();
        let last = store.append(at, &events)?;
        let first = last + 1 - events.len() as u64;
        for event in &events {
            // A turn ended by a restart is followed by its continuation; `recover` wakes the
            // queue itself once that is settled.
            if let Event::TurnEnded {
                thread_id,
                turn_id,
                cause,
                ..
            } = event
            {
                let wake = !matches!(cause.as_deref(), Some("server_restart" | "server_shutdown"));
                let _ = self.ended.send((thread_id.clone(), turn_id.clone(), wake));
            }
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

    fn active_turn(&self, thread_id: &str) -> Option<String> {
        self.store
            .lock()
            .unwrap()
            .thread(thread_id)
            .ok()
            .flatten()
            .and_then(|d| d.thread.active_turn_id)
    }
}

/// What the pump knows about the current turn.
#[derive(Default)]
struct TurnState {
    turn_id: Option<String>,
    items: HashMap<BlockKey, String>,
    finished: HashSet<String>,
    /// tool_use_id → item id.
    tools: HashMap<String, String>,
    /// Streamed text not yet in the log, in arrival order.
    pending: Vec<(String, String)>,
    /// Thinking items not yet in the log: they appear once they have text, never empty.
    unstarted: HashSet<String>,
    /// A background task finished while no turn was running; the agent is about to start one.
    notice: Option<String>,
}

/// Turn one session's adapter events into store events until the process exits.
async fn pump(
    inner: Weak<Inner>,
    thread_id: String,
    session: Arc<dyn AgentSession>,
    mut events: mpsc::UnboundedReceiver<nc_agent::Event>,
    // The agent's authorities, kept for as long as it runs: a sealed one is a file that goes
    // when this does.
    _held: Vec<provable_trust::Acquired>,
) {
    // Only a weak handle on the session, so dropping the engine still kills the process.
    let session = Arc::downgrade(&session);
    let mut st = TurnState::default();
    let mut tick = tokio::time::interval(FLUSH_EVERY);
    loop {
        tokio::select! {
            ev = events.recv() => {
                let Some(ev) = ev else { break };
                let Some(inner) = inner.upgrade() else { break };
                let exited = matches!(ev, nc_agent::Event::Exited { .. });
                handle(&inner, &thread_id, &mut st, ev);
                if exited {
                    let mut runs = inner.runs.lock().unwrap();
                    // Only forget the session if it is still this one.
                    if let Some(me) = session.upgrade()
                        && runs.get(&thread_id).is_some_and(|s| Arc::ptr_eq(s, &me))
                    {
                        runs.remove(&thread_id);
                    }
                    break;
                }
            }
            _ = tick.tick() => {
                let Some(inner) = inner.upgrade() else { break };
                flush(&inner, &thread_id, &mut st);
            }
        }
    }
}

/// A request's id in the log. The provider's ids are only unique within one process, so the
/// turn's id goes in front.
fn request_id(turn_id: &str, provider_id: &str) -> String {
    format!("{turn_id}/{provider_id}")
}

fn provider_request_id(logged: &str) -> &str {
    logged.rsplit_once('/').map_or(logged, |(_, id)| id)
}

fn record(inner: &Inner, events: Vec<Event>) {
    if let Err(e) = inner.append(events) {
        tracing::warn!(error = %e, "provider event not recorded");
    }
}

fn flush(inner: &Inner, thread_id: &str, st: &mut TurnState) {
    if st.pending.is_empty() {
        return;
    }
    let events = st
        .pending
        .drain(..)
        .map(|(item_id, text)| Event::ItemTextAppended {
            thread_id: thread_id.to_owned(),
            item_id,
            text,
        })
        .collect();
    record(inner, events);
}

fn handle(inner: &Inner, thread_id: &str, st: &mut TurnState, ev: nc_agent::Event) {
    use nc_agent::Event as A;
    let tid = || thread_id.to_owned();
    if st.turn_id.is_none() && !matches!(ev, A::Exited { .. }) {
        st.turn_id = inner.active_turn(thread_id);
    }
    if st.turn_id.is_none()
        && matches!(
            ev,
            A::BlockStarted { .. } | A::BlockDone { .. } | A::PermissionRequest(_)
        )
    {
        own_turn(inner, thread_id, st);
    }
    match ev {
        A::Init { session_id, .. } => {
            if !session_id.is_empty() {
                let current = inner
                    .store
                    .lock()
                    .unwrap()
                    .thread(thread_id)
                    .ok()
                    .flatten()
                    .map(|d| d.thread.provider_session_id);
                if current.as_deref() != Some(session_id.as_str()) {
                    record(
                        inner,
                        vec![Event::SessionBound {
                            thread_id: tid(),
                            provider_session_id: session_id,
                        }],
                    );
                }
            }
        }
        A::TaskNotification { summary } => {
            // During a turn the model hears of it there; otherwise the agent starts a turn.
            if st.turn_id.is_none() {
                st.notice = Some(summary);
            }
        }
        A::BlockStarted { key, block, .. } => {
            flush(inner, thread_id, st);
            start_item(inner, thread_id, st, key, &block);
        }
        A::Delta { key, kind, text } => {
            if kind == DeltaKind::ToolInput {
                return; // the final input comes with the finished block
            }
            let Some(item_id) = st.items.get(&key).cloned() else {
                return;
            };
            if st.finished.contains(&item_id) {
                return;
            }
            if st.unstarted.contains(&item_id) {
                if text.trim().is_empty() {
                    return;
                }
                materialize(inner, thread_id, st, &item_id);
            }
            let _ = inner.pushes.send(Push::Delta(Delta {
                thread_id: tid(),
                item_id: item_id.clone(),
                text: text.clone(),
            }));
            match st.pending.last_mut() {
                Some((id, t)) if *id == item_id => t.push_str(&text),
                _ => st.pending.push((item_id, text)),
            }
        }
        A::BlockDone {
            key,
            block,
            aborted,
            ..
        } => {
            flush(inner, thread_id, st);
            if !st.items.contains_key(&key) {
                start_item(inner, thread_id, st, key.clone(), &block);
            }
            let Some(item_id) = st.items.get(&key).cloned() else {
                return;
            };
            if !st.finished.insert(item_id.clone()) {
                return;
            }
            if st.unstarted.contains(&item_id) {
                // A thinking block: shown only if it ended up with text.
                if matches!(&block, Block::Thinking { text } if text.trim().is_empty()) {
                    st.unstarted.remove(&item_id);
                    return;
                }
                materialize(inner, thread_id, st, &item_id);
            }
            let (text, tool_input) = match block {
                Block::Text { text } | Block::Thinking { text } => (Some(text), None),
                Block::ToolUse { input, .. } => (None, Some(input)),
                Block::Other { .. } => (None, None),
            };
            record(
                inner,
                vec![Event::ItemFinished {
                    thread_id: tid(),
                    item_id,
                    text,
                    tool_input,
                    aborted,
                }],
            );
        }
        A::ToolResult {
            tool_use_id,
            content,
            is_error,
            ..
        } => {
            if let Some(item_id) = st.tools.get(&tool_use_id).cloned() {
                record(
                    inner,
                    vec![Event::ToolResultRecorded {
                        thread_id: tid(),
                        item_id,
                        content,
                        is_error,
                    }],
                );
            }
        }
        A::PermissionRequest(req) => {
            flush(inner, thread_id, st);
            let Some(turn_id) = st.turn_id.clone() else {
                return;
            };
            record(
                inner,
                vec![Event::RequestOpened {
                    thread_id: tid(),
                    turn_id: turn_id.clone(),
                    request_id: request_id(&turn_id, &req.id),
                    item_id: req.tool_use_id.and_then(|t| st.tools.get(&t).cloned()),
                    tool_name: req.tool_name,
                    input: req.input,
                    description: req.description,
                }],
            );
        }
        A::PermissionWithdrawn { id } => {
            let Some(turn_id) = &st.turn_id else { return };
            let _ = inner.append(vec![Event::RequestResolved {
                thread_id: tid(),
                request_id: request_id(turn_id, &id),
                resolution: Resolution::Expired,
            }]);
        }
        A::TurnEnded(end) => {
            flush(inner, thread_id, st);
            if let Some(turn_id) = st.turn_id.take() {
                let outcome = match end.outcome {
                    nc_agent::Outcome::Completed => Outcome::Completed,
                    nc_agent::Outcome::Interrupted => Outcome::Interrupted,
                    nc_agent::Outcome::Failed => Outcome::Failed,
                };
                let error = (outcome == Outcome::Failed)
                    .then(|| end.result.clone().unwrap_or_else(|| end.errors.join("; ")));
                record(
                    inner,
                    vec![Event::TurnEnded {
                        thread_id: tid(),
                        turn_id,
                        outcome,
                        cause: None,
                        error,
                        cost_usd: end.cost_usd,
                    }],
                );
            }
            *st = TurnState::default();
        }
        A::Exited { code, stderr_tail } => {
            flush(inner, thread_id, st);
            if inner.shutting_down.load(Ordering::SeqCst) {
                return; // leave the turn running, for the next start to continue
            }
            if let Some(turn_id) = st.turn_id.take().or_else(|| inner.active_turn(thread_id)) {
                record(
                    inner,
                    vec![Event::TurnEnded {
                        thread_id: tid(),
                        turn_id,
                        outcome: Outcome::Failed,
                        cause: Some("provider_exited".into()),
                        error: Some(format!(
                            "agent exited ({code:?}): {}",
                            stderr_tail.join("\n")
                        )),
                        cost_usd: None,
                    }],
                );
            }
        }
    }
}

/// The agent is working with no turn of ours running: it started one by itself (a background
/// command finished). Give that work a turn, so it is shown and the thread counts as running.
fn own_turn(inner: &Inner, thread_id: &str, st: &mut TurnState) {
    let turn_id = new_id();
    let origin = st
        .notice
        .take()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Claude continued on its own".to_owned());
    match inner.append(vec![Event::TurnStarted {
        thread_id: thread_id.to_owned(),
        turn_id: turn_id.clone(),
        continues: None,
        origin: Some(origin),
    }]) {
        Ok(_) => st.turn_id = Some(turn_id),
        // A turn of the user's started at the same moment; the work lands there.
        Err(_) => st.turn_id = inner.active_turn(thread_id),
    }
}

fn start_item(inner: &Inner, thread_id: &str, st: &mut TurnState, key: BlockKey, block: &Block) {
    let Some(turn_id) = st.turn_id.clone() else {
        return;
    };
    let (kind, text, tool) = match block {
        Block::Text { text } => (ItemKind::AssistantText, text.clone(), None),
        Block::Thinking { text } => (ItemKind::Thinking, text.clone(), None),
        Block::ToolUse { id, name, input } => (
            ItemKind::ToolCall,
            String::new(),
            Some(ToolCall {
                tool_use_id: id.clone(),
                name: name.clone(),
                input: input.clone(),
            }),
        ),
        Block::Other { .. } => return,
    };
    let item_id = format!("{turn_id}/{}/{}", key.message_id, key.index);
    if let Some(t) = &tool {
        st.tools.insert(t.tool_use_id.clone(), item_id.clone());
    }
    st.items.insert(key, item_id.clone());
    if kind == ItemKind::Thinking && text.trim().is_empty() {
        st.unstarted.insert(item_id);
        return;
    }
    record(
        inner,
        vec![Event::ItemStarted {
            thread_id: thread_id.to_owned(),
            turn_id,
            item_id,
            kind,
            text,
            tool,
        }],
    );
}

/// Record a deferred thinking item's start, now that it has text.
fn materialize(inner: &Inner, thread_id: &str, st: &mut TurnState, item_id: &str) {
    st.unstarted.remove(item_id);
    let Some(turn_id) = st.turn_id.clone() else {
        return;
    };
    record(
        inner,
        vec![Event::ItemStarted {
            thread_id: thread_id.to_owned(),
            turn_id,
            item_id: item_id.to_owned(),
            kind: ItemKind::Thinking,
            text: String::new(),
            tool: None,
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

fn validate_permission_mode(mode: &str) -> Result<()> {
    match mode {
        "default" | "acceptEdits" | "plan" => Ok(()),
        other => Err(Error::Invalid(format!(
            "unsupported permission mode {other:?} (expected default, acceptEdits, or plan)"
        ))),
    }
}

/// Fallback bounded file walk for non-git directories, skipping hidden dirs and build caches.
fn walk_files(root: &Path, cap: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = entry.file_name().into_string().ok() else {
                continue;
            };
            if name.starts_with('.') || name == "target" || name == "node_modules" {
                continue;
            }
            if path.is_dir() {
                stack.push(path);
            } else if path.is_file()
                && let Ok(rel) = path.strip_prefix(root)
            {
                out.push(rel.to_string_lossy().into_owned());
                if out.len() >= cap {
                    return out;
                }
            }
        }
    }
    out
}

/// Score a relative file path against lowercased query tokens. `None` if any token fails to match.
fn score_path(path: &str, tokens: &[&str]) -> Option<i32> {
    let lower = path.to_lowercase();
    let base = lower.rsplit('/').next().unwrap_or(&lower);
    let mut score = 0i32;
    for tok in tokens {
        if base == *tok {
            score += 200;
        } else if base.starts_with(tok) {
            score += 120;
        } else if base.contains(tok) {
            score += 80;
        } else if lower.contains(tok) {
            score += 40;
        } else if is_subsequence(tok, &lower) {
            score += 15;
        } else {
            return None;
        }
    }
    // Prefer shorter, shallower paths on ties.
    score -= (path.len() as i32) / 4;
    Some(score)
}

fn is_subsequence(needle: &str, haystack: &str) -> bool {
    let mut it = haystack.chars();
    needle.chars().all(|c| it.any(|h| h == c))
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

    #[test]
    fn path_scoring_prefers_exact_and_basename_matches() {
        let exact = score_path("crates/server/src/engine.rs", &["engine.rs"]).unwrap();
        let substr = score_path("crates/server/tests/engine.rs", &["engine"]).unwrap();
        let fuzzy = score_path("crates/server/src/listener.rs", &["lsnr"]).unwrap();
        assert!(exact > substr);
        assert!(substr > fuzzy);
        assert!(score_path("crates/server/src/git.rs", &["zzz"]).is_none());
    }
}
