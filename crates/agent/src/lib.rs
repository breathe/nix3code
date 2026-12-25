//! Shared provider and session contracts for nix3code agent adapters.
//!
//! Every agent backend (Claude Code, ACP / Antigravity, and future Codex or barz adapters)
//! translates its wire protocol into these normalized events and implements [`Provider`] +
//! [`AgentSession`], keeping orchestration in `nc-server` provider-agnostic.

use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

pub mod confinement;
pub use confinement::ConfinementPolicy;

use serde::Serialize;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::mpsc;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
pub type StartedSession = (Arc<dyn AgentSession>, mpsc::UnboundedReceiver<Event>);

/// A child process's stdio pipes, or a fake's in tests.
pub struct Transport {
    pub stdin: Box<dyn AsyncWrite + Send + Unpin>,
    pub stdout: Box<dyn AsyncRead + Send + Unpin>,
    pub stderr: Option<Box<dyn AsyncRead + Send + Unpin>>,
    pub child: Option<Child>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dir {
    Send,
    Recv,
    Stderr,
}

/// Sees every wire line in both directions, before parsing. Fixture recorders use it.
pub type Tap = Arc<dyn Fn(Dir, &str) + Send + Sync>;

/// A content block of an assistant message. Upserts are keyed by this.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct BlockKey {
    pub message_id: String,
    pub index: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Block {
    Text {
        text: String,
    },
    Thinking {
        text: String,
    },
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    /// A block type the adapter doesn't model (for example redacted thinking).
    Other {
        raw: Value,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeltaKind {
    Text,
    Thinking,
    ToolInput,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PermissionRequest {
    /// The provider's request id; answer with [`AgentSession::respond`].
    pub id: String,
    pub tool_name: String,
    pub tool_use_id: Option<String>,
    pub input: Value,
    /// Short summary of the call, such as the file name or shell command.
    pub description: Option<String>,
    pub suggestions: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Completed,
    Interrupted,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TurnEnd {
    pub session_id: String,
    pub outcome: Outcome,
    /// The final text on success, or the error message on failure.
    pub result: Option<String>,
    pub errors: Vec<String>,
    pub cost_usd: Option<f64>,
    pub duration_ms: Option<u64>,
    pub num_turns: Option<u64>,
    /// Tool calls refused during the turn, as the provider reports them.
    pub denials: Vec<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    /// Sent when a session initializes or starts a turn. Carries the provider's canonical
    /// session id, which may replace the placeholder id chosen at thread creation.
    Init {
        session_id: String,
        model: Option<String>,
        cwd: Option<String>,
        version: Option<String>,
        capabilities: Vec<String>,
    },
    BlockStarted {
        key: BlockKey,
        parent_tool_use_id: Option<String>,
        block: Block,
    },
    Delta {
        key: BlockKey,
        kind: DeltaKind,
        text: String,
    },
    /// The block's final content. May come more than once for a key; the last one wins.
    BlockDone {
        key: BlockKey,
        parent_tool_use_id: Option<String>,
        block: Block,
        aborted: bool,
    },
    ToolResult {
        tool_use_id: String,
        parent_tool_use_id: Option<String>,
        content: Value,
        is_error: bool,
    },
    PermissionRequest(PermissionRequest),
    /// The provider withdrew a permission request it had sent; don't answer it.
    PermissionWithdrawn {
        id: String,
    },
    /// The requested permission mode (e.g. native `"auto"`) was unavailable on this
    /// provider/model/account, so the adapter fell back conservatively to `effective`.
    ModeFallback {
        requested: String,
        effective: String,
        reason: String,
    },
    /// Background work (e.g. a command the model left running) finished and the provider
    /// is starting a turn of its own to tell the model.
    TaskNotification {
        summary: String,
    },
    TurnEnded(TurnEnd),
    /// The provider session ended (stdout closed). Always the last event.
    Exited {
        code: Option<i32>,
        stderr_tail: Vec<String>,
    },
}

/// The owner's answer to a permission request.
#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    /// Run the tool, with its input as requested or replaced.
    Allow { updated_input: Option<Value> },
    /// Refuse; `message` reaches the model as the tool result. `interrupt` also ends the turn.
    Deny { message: String, interrupt: bool },
}

#[derive(Debug)]
pub enum Error {
    Io(std::io::Error),
    /// The provider process is gone.
    Closed,
    Timeout,
    /// The provider answered a control request with an error.
    Refused(String),
    /// No open permission request has this id (answered already, or withdrawn).
    UnknownRequest(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "provider I/O: {e}"),
            Error::Closed => f.write_str("provider process is gone"),
            Error::Timeout => f.write_str("provider did not answer in time"),
            Error::Refused(e) => write!(f, "provider refused: {e}"),
            Error::UnknownRequest(id) => write!(f, "no open permission request {id}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// A model offered by a provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelInfo {
    pub id: String,
    pub name: String,
    pub description: String,
    /// Whether this model is known to support the provider's native Auto reviewer (`None`
    /// when determined at session start, e.g. by account eligibility).
    pub supports_auto_mode: Option<bool>,
}

/// Whether an account directory is currently signed in with its provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthStatus {
    pub signed_in: bool,
    pub email: Option<String>,
}

/// An interactive browser sign-in waiting either for a pasted code (`user_code == None`,
/// Claude & Antigravity) or for the user to approve a one-time device code in their browser
/// (`user_code == Some(...)`, Codex).
pub struct LoginHandle {
    pub url: String,
    pub user_code: Option<String>,
    pub child: Child,
    pub stdin: ChildStdin,
    /// Held so the login process can keep writing without hitting EPIPE.
    pub _stdout: Lines<BufReader<ChildStdout>>,
}

/// A stdio MCP server handed to an agent session at spawn time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerConfig {
    pub name: String,
    /// Absolute path to the executable (for example the pinned `nix3code` binary).
    pub command: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

/// Parameters for starting or resuming a provider session.
#[derive(Debug, Clone)]
pub struct StartRequest {
    pub cwd: PathBuf,
    pub add_dirs: Vec<PathBuf>,
    pub config_dir: PathBuf,
    pub session_id: String,
    pub resume: bool,
    pub model: String,
    pub permission_mode: String,
    pub env: Vec<(String, String)>,
    /// Stdio MCP servers to wire into the agent session.
    pub mcp_servers: Vec<McpServerConfig>,
    /// Optional OS-level process confinement wrapping the spawned provider CLI.
    pub confinement: Option<ConfinementPolicy>,
}

/// One live provider session.
pub trait AgentSession: Send + Sync {
    /// Send a user message, starting a turn when idle.
    fn send<'a>(&'a self, text: &'a str) -> BoxFuture<'a, Result<()>>;

    /// Stop the current turn.
    fn interrupt(&self) -> BoxFuture<'_, Result<()>>;

    /// Answer an open permission request.
    fn respond<'a>(&'a self, request_id: &'a str, decision: Decision) -> BoxFuture<'a, Result<()>>;

    /// Explicitly override a provider-native guardian denial (e.g. Codex
    /// `thread/approveGuardianDeniedAction`). Providers without guardian override return
    /// [`Error::Refused`].
    fn approve_guardian_denied_action<'a>(&'a self, _event: Value) -> BoxFuture<'a, Result<()>> {
        Box::pin(async {
            Err(Error::Refused(
                "this provider does not support guardian denial override".into(),
            ))
        })
    }

    /// Close stdin and wait briefly for the process to exit gracefully.
    fn close(&self) -> BoxFuture<'_, ()>;

    /// Terminate the process without waiting.
    fn kill(&self) -> BoxFuture<'_, ()>;
}

/// A coding-agent backend (Claude Code, Antigravity/ACP, etc.).
pub trait Provider: Send + Sync + 'static {
    /// Wire identifier stored on accounts (`"claude"`, `"antigravity"`, ...).
    fn kind(&self) -> &'static str;

    /// Prepare a fresh, host-created profile for an explicitly selected machine login.
    fn machine_login(
        &self,
        _home: &Path,
        _profile: &Path,
        _identity: &str,
    ) -> Result<Arc<dyn Provider>> {
        Err(Error::Refused(
            "machine login unsupported for this provider".into(),
        ))
    }

    /// Display name shown to users (`"Claude"`, `"Antigravity"`, ...).
    fn name(&self) -> &'static str;

    /// Model id selected by default when creating a thread with this provider.
    fn default_model(&self) -> &'static str;

    /// Models this pinned provider offers.
    fn models(&self) -> Vec<ModelInfo>;

    /// Start (or resume) a live session for one thread.
    fn start(&self, req: StartRequest) -> BoxFuture<'_, Result<StartedSession>>;

    /// Check whether `config_dir` is signed in. `Ok(None)` when the provider has no CLI to probe
    /// (e.g. unit-test fakes).
    fn check_auth<'a>(
        &'a self,
        config_dir: &'a Path,
        env: &'a [(String, String)],
    ) -> BoxFuture<'a, Result<Option<AuthStatus>>>;

    /// Start an interactive browser sign-in in `config_dir` and return its OAuth URL + stdin
    /// handle for submitting the code.
    fn start_login<'a>(
        &'a self,
        config_dir: &'a Path,
        env: &'a [(String, String)],
    ) -> BoxFuture<'a, Result<LoginHandle>>;
}
