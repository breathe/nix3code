//! The WebSocket protocol between clients and the server.
//!
//! One connection per client, on the server's tailnet address, at [`WS_PATH`]. The upgrade
//! carries the device's proof (and its token, once enrolled) in headers. Each client frame is a
//! command whose `body` is a JSON string, signed as it is (method `CMD`, path = the op), so the
//! signature covers the exact bytes. Server frames are not signed.

use serde::{Deserialize, Serialize};

use crate::{Delta, Stored};

pub const WS_PATH: &str = "/v1/ws";
/// What the upgrade request is signed as.
pub const UPGRADE_METHOD: &str = "GET";
/// What each command is signed as; the path is the op.
pub const COMMAND_METHOD: &str = "CMD";

/// Upgrade headers. Without a token, the connection may only enroll.
pub mod header {
    /// The device token, base64url.
    pub const TOKEN: &str = "x-nc-token";
    /// The device's SEC1 P-256 public key, hex.
    pub const KEY: &str = "x-nc-key";
    /// Unix seconds.
    pub const TS: &str = "x-nc-ts";
    /// 16 bytes, hex.
    pub const NONCE: &str = "x-nc-nonce";
    /// DER ECDSA signature, base64url.
    pub const SIG: &str = "x-nc-sig";
}

/// Client → server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Command {
    pub id: u64,
    pub op: String,
    /// The op's arguments as a JSON string (see [`ops`]).
    pub body: String,
    pub ts: u64,
    /// Hex.
    pub nonce: String,
    /// Base64url DER.
    pub sig: String,
}

/// Server → client.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum ServerFrame {
    Reply {
        id: u64,
        ok: serde_json::Value,
    },
    Error {
        id: u64,
        code: ErrorCode,
        message: String,
    },
    /// A logged event for a subscription. Shell subscribers get thread-level events only;
    /// thread subscribers get every event of their threads.
    Event {
        event: Stored,
    },
    /// Streamed text for a subscribed thread, ahead of the log.
    Delta {
        delta: Delta,
    },
    /// Raw PTY bytes (standard base64) from a subscribed terminal, starting at byte `offset`
    /// in the terminal's output stream.
    TerminalOutput {
        terminal_id: String,
        offset: u64,
        data_b64: String,
    },
    /// A subscribed terminal's shell process exited.
    TerminalExit {
        terminal_id: String,
        #[serde(default)]
        code: Option<i32>,
        #[serde(default)]
        signal: Option<i32>,
    },
    /// The server dropped events for this connection; subscribe again.
    Resync,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    Unauthorized,
    BadRequest,
    NotFound,
    Busy,
    NotRunning,
    Provider,
    Internal,
}

/// The ops and their bodies. Replies are noted on each.
pub mod ops {
    use super::*;

    /// → [`crate::Shell`]
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
    pub struct ShellSubscribe {}

    /// → [`crate::ThreadDetail`]
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct ThreadSubscribe {
        pub thread_id: String,
    }

    /// → null
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct ThreadUnsubscribe {
        pub thread_id: String,
    }

    /// → [`Created`]
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct ProjectAdd {
        pub path: String,
        pub name: String,
    }

    fn default_provider() -> String {
        "claude".into()
    }

    /// → [`Created`]. `config_dir` must be absent or null for legacy clients.
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct AccountAdd {
        /// Provider kind (`"claude"`, `"antigravity"`, ...); defaults to `"claude"`.
        #[serde(default = "default_provider")]
        pub provider: String,
        pub label: String,
        pub config_dir: Option<String>,
        /// The authorization domain the login starts in.
        #[serde(default)]
        pub domain_id: Option<String>,
    }

    /// Put a login in a domain, or (`None`) take it out of every one. → null
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct AccountAssign {
        pub account_id: String,
        pub domain_id: Option<String>,
    }

    /// Add an authorization domain (`domain_id: None`) or replace one, whole. → [`Created`]
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct DomainSet {
        pub domain_id: Option<String>,
        pub name: String,
        pub roots: Vec<String>,
        #[serde(default)]
        pub authorities: Vec<crate::DomainAuthority>,
    }

    /// Whether this server has each credential a domain's agents are given. → [`DomainChecked`]
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct DomainCheck {
        pub domain_id: String,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct DomainChecked {
        pub authorities: Vec<AuthorityState>,
        /// Authorities the server has for this domain, whether the domain names them or not.
        pub available: Vec<String>,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct AuthorityState {
        pub name: String,
        pub family: String,
        /// Whether the server has it, for this domain, in a form it can hand to an agent.
        pub had: bool,
        /// The chain it stands on when had; why not when not.
        pub detail: String,
    }

    /// Ask the provider whether the login is signed in. → [`LoginState`]
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct AccountCheck {
        pub account_id: String,
    }

    /// Start the provider's own sign-in for this login, on the server. → [`LoginStarted`]
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct AccountLoginStart {
        pub account_id: String,
    }

    /// The page to sign in on, in any browser. For paste-code providers (`user_code == None`),
    /// the page ends by showing a code to paste back; for device-code providers (`user_code ==
    /// Some(...)`, e.g. Codex), the user enters `user_code` on that page and confirms completion.
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct LoginStarted {
        pub url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub user_code: Option<String>,
    }

    /// Hand the sign-in the code its page showed. → [`LoginState`]
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct AccountLoginFinish {
        pub account_id: String,
        pub code: String,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct LoginState {
        pub signed_in: bool,
        pub email: Option<String>,
    }

    /// → [`Created`]
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct ThreadCreate {
        pub project_id: String,
        pub account_id: String,
        pub title: String,
        pub model: String,
    }

    /// A file or image attached to a composer message (materialized privately on the server
    /// outside SQLite and cleaned up when the thread is deleted).
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct Attachment {
        pub name: String,
        pub mime_type: String,
        pub data_b64: String,
    }

    /// Start a thread with its first message, in a directory on the server. The directory
    /// becomes a project if it isn't one yet, and the title comes from the message.
    /// → [`Started`]
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct ThreadStart {
        pub path: String,
        #[serde(default)]
        pub add_dirs: Vec<String>,
        pub account_id: String,
        pub model: String,
        pub text: String,
        #[serde(default)]
        pub attachments: Vec<Attachment>,
        /// Run the thread in a git worktree of its own, on a new branch from what the
        /// directory's repository has checked out.
        #[serde(default)]
        pub worktree: bool,
        /// Permission/interaction mode (`"plan"`, `"default"`, `"acceptEdits"`, `"auto"`, `"bypassPermissions"`).
        #[serde(default)]
        pub permission_mode: Option<String>,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct Started {
        pub thread_id: String,
        pub turn_id: String,
    }

    /// What a turn changed, file by file, with each file's patch. → [`TurnDiff`]
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct TurnDiffGet {
        pub thread_id: String,
        pub turn_id: String,
    }

    fn default_true() -> bool {
        true
    }

    /// Restore the thread's working directory to a turn's checkpoint. → null
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct TurnRollback {
        pub thread_id: String,
        pub turn_id: String,
        #[serde(default = "default_true")]
        pub to_before: bool,
    }

    /// → null
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct ThreadRename {
        pub thread_id: String,
        pub title: String,
    }

    /// → null
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct ThreadPin {
        pub thread_id: String,
        pub pinned: bool,
    }

    /// → null
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct ThreadArchive {
        pub thread_id: String,
        pub archived: bool,
    }

    /// Delete a thread and clean up its worktree and checkpoint refs. → null
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct ThreadDelete {
        pub thread_id: String,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct TurnDiff {
        pub files: Vec<FileDiff>,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct FileDiff {
        #[serde(flatten)]
        pub change: crate::FileChange,
        /// The unified diff, from its `diff --git` line; `None` when too large to show.
        pub patch: Option<String>,
    }

    /// What this server can run. → [`CatalogReply`]
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
    pub struct Catalog {}

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct CatalogReply {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub subscription_ids: Option<Vec<String>>,
        pub host: String,
        pub providers: Vec<Provider>,
        /// Active OS confinement boundary for agent CLIs on this host
        /// (`"macos-seatbelt"`, `"linux-bwrap"`, or `"unconfined"`).
        #[serde(default)]
        pub confinement: String,
        /// True when domains and accounts are managed declaratively via `nix3code.server.v1`
        /// (clients render Settings read-only except for runtime Sign in / Enroll actions).
        #[serde(default)]
        pub managed: bool,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct Provider {
        /// Matches [`crate::Account::provider`].
        pub kind: String,
        pub name: String,
        pub default_model: String,
        pub models: Vec<Model>,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct Model {
        pub id: String,
        pub name: String,
        pub description: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub supports_auto_mode: Option<bool>,
    }

    /// The directories inside a directory on the server (`None`: the home directory), for
    /// choosing where a thread runs. → [`DirListing`]
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
    pub struct FsList {
        pub path: Option<String>,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct DirListing {
        pub path: String,
        pub parent: Option<String>,
        pub home: String,
        /// Names, sorted, without hidden ones.
        pub dirs: Vec<String>,
    }

    /// Change a thread's permission/interaction mode (`"plan"`, `"default"`, `"acceptEdits"`, `"auto"`, `"bypassPermissions"`). → null
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct ThreadModeSet {
        pub thread_id: String,
        pub permission_mode: String,
    }

    /// Search workspace files (gitignore-aware in git repos) for `@`-mentions and inspection.
    /// → [`FileSearchReply`]
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct FsSearch {
        pub path: String,
        #[serde(default)]
        pub query: String,
        #[serde(default)]
        pub limit: Option<u32>,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct FileSearchReply {
        pub files: Vec<String>,
    }

    /// Read a bounded slice of a file on the server. → [`FileReadReply`]
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct FsRead {
        pub path: String,
        #[serde(default)]
        pub start_line: Option<u32>,
        #[serde(default)]
        pub end_line: Option<u32>,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct FileReadReply {
        pub path: String,
        pub content: String,
        pub total_lines: u32,
        pub start_line: u32,
        pub end_line: u32,
        pub truncated: bool,
        pub binary: bool,
    }

    /// → [`Created`] (the turn)
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct ThreadSend {
        pub thread_id: String,
        pub text: String,
        #[serde(default)]
        pub attachments: Vec<Attachment>,
    }

    /// Interrupt a running turn (if any) and run `text` as the next turn immediately. → [`Created`]
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct ThreadSteer {
        pub thread_id: String,
        pub text: String,
        #[serde(default)]
        pub attachments: Vec<Attachment>,
    }

    /// Explicitly override a Codex guardian denial recorded on `item_id`
    /// (`thread/approveGuardianDeniedAction`). Owner-only. → null
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct ThreadOverrideGuardian {
        pub thread_id: String,
        pub item_id: String,
    }

    /// Edit a queued message's text before its turn starts. → null
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct ThreadQueueEdit {
        pub thread_id: String,
        pub message_id: String,
        pub text: String,
    }

    /// Move a queued message to 0-based position `index`. → null
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct ThreadQueueMove {
        pub thread_id: String,
        pub message_id: String,
        pub index: u32,
    }

    /// Withdraw a message that is waiting for the running turn to end.
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct ThreadUnqueue {
        pub thread_id: String,
        pub message_id: String,
    }

    /// Cancel a pending peer-review return notice (while queued or after its turn has started)
    /// without interrupting the reviewer's turn.
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct ThreadReviewCancel {
        pub thread_id: String,
        /// The receipt's delivery id (`PendingReview.message`).
        pub message_id: String,
    }

    /// → [`UsageSummary`]
    #[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct UsageSummaryGet {
        #[serde(default)]
        pub project_id: Option<String>,
        /// Optional rolling lookback window in hours (`1..=8760`; omit for all recorded history).
        #[serde(default)]
        pub window_hours: Option<u32>,
    }

    /// List durable scheduled tasks (optionally scoped to one thread and/or including inactive).
    #[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct ScheduleList {
        #[serde(default)]
        pub thread_id: Option<String>,
        #[serde(default)]
        pub include_inactive: bool,
    }

    /// Cancel an active durable scheduled task by exact id.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct ScheduleCancel {
        pub schedule_id: String,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct ProviderUsage {
        pub provider: String,
        pub turns: u64,
        pub cost_usd: f64,
        pub turns_with_cost: u64,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct ModelUsage {
        pub provider: String,
        pub model: String,
        pub turns: u64,
        pub cost_usd: f64,
        pub turns_with_cost: u64,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct ProjectUsage {
        pub project_id: String,
        pub project_name: String,
        pub turns: u64,
        pub cost_usd: f64,
        pub turns_with_cost: u64,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct UsageSummary {
        #[serde(skip_serializing_if = "Option::is_none")]
        pub since_ms: Option<i64>,
        pub total_turns: u64,
        pub completed_turns: u64,
        pub failed_turns: u64,
        pub interrupted_turns: u64,
        pub running_turns: u64,
        pub total_cost_usd: f64,
        pub turns_with_cost: u64,
        pub by_provider: Vec<ProviderUsage>,
        pub by_model: Vec<ModelUsage>,
        pub by_project: Vec<ProjectUsage>,
    }

    /// → null
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct ThreadInterrupt {
        pub thread_id: String,
    }

    /// → null
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct RequestRespond {
        pub thread_id: String,
        pub request_id: String,
        pub allow: bool,
        /// Replacement tool input (e.g. `AskUserQuestion` with `answers` populated).
        #[serde(default)]
        pub updated_input: Option<serde_json::Value>,
        /// Optional denial message forwarded to the agent.
        #[serde(default)]
        pub message: Option<String>,
        /// When denying, whether to also interrupt the turn.
        #[serde(default)]
        pub interrupt: Option<bool>,
    }

    /// → [`EnrollStarted`]. Only on a connection without a token.
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct EnrollStart {
        pub label: String,
    }

    /// → [`EnrollStatus`]
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct EnrollPoll {
        pub enrollment_id: String,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct Created {
        pub id: String,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct EnrollStarted {
        pub enrollment_id: String,
        /// Show this; the owner types it into `nix3code devices approve` on the server.
        pub code: String,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(tag = "status", rename_all = "snake_case")]
    pub enum EnrollStatus {
        Pending,
        Approved { token: String },
        Expired,
    }

    pub const DEFAULT_TERMINAL_COLS: u16 = 80;
    pub const DEFAULT_TERMINAL_ROWS: u16 = 24;

    fn default_cols() -> u16 {
        DEFAULT_TERMINAL_COLS
    }

    fn default_rows() -> u16 {
        DEFAULT_TERMINAL_ROWS
    }

    /// Open an interactive PTY terminal in a thread's working directory or at `path`.
    /// → [`TerminalOpened`]
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct TerminalOpen {
        #[serde(default)]
        pub thread_id: Option<String>,
        #[serde(default)]
        pub path: Option<String>,
        #[serde(default = "default_cols")]
        pub cols: u16,
        #[serde(default = "default_rows")]
        pub rows: u16,
    }

    impl Default for TerminalOpen {
        fn default() -> Self {
            TerminalOpen {
                thread_id: None,
                path: None,
                cols: DEFAULT_TERMINAL_COLS,
                rows: DEFAULT_TERMINAL_ROWS,
            }
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
    #[serde(tag = "state", rename_all = "snake_case")]
    pub enum TerminalStatus {
        #[default]
        Running,
        Exited {
            #[serde(default)]
            code: Option<i32>,
            #[serde(default)]
            signal: Option<i32>,
        },
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct TerminalInfo {
        pub terminal_id: String,
        #[serde(default)]
        pub thread_id: Option<String>,
        pub cwd: String,
        pub shell: String,
        pub cols: u16,
        pub rows: u16,
        #[serde(default)]
        pub status: TerminalStatus,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct TerminalOpened {
        #[serde(flatten)]
        pub info: TerminalInfo,
        /// Byte offset at the end of `data_b64` in the terminal's output stream.
        #[serde(default)]
        pub offset: u64,
        /// Recent output bytes captured so far, standard base64.
        #[serde(default)]
        pub data_b64: String,
    }

    /// List live terminals, optionally filtered to one thread. → [`TerminalListReply`]
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
    pub struct TerminalList {
        #[serde(default)]
        pub thread_id: Option<String>,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct TerminalListReply {
        pub terminals: Vec<TerminalInfo>,
    }

    /// Attach to an existing terminal and get its recent scrollback. → [`TerminalOpened`]
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct TerminalSubscribe {
        pub terminal_id: String,
    }

    /// Detach from a terminal's output stream without closing it. → null
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct TerminalUnsubscribe {
        pub terminal_id: String,
    }

    /// Write raw bytes (standard base64) to a terminal's PTY input. → null
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct TerminalInput {
        pub terminal_id: String,
        pub data_b64: String,
    }

    /// Resize a terminal's PTY window. → null
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct TerminalResize {
        pub terminal_id: String,
        pub cols: u16,
        pub rows: u16,
    }

    /// Terminate a terminal's shell process and drop its session. → null
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct TerminalClose {
        pub terminal_id: String,
    }

    /// Read this host's cached Provable status (`provable.status.v4`, zero network).
    /// → [`EvidenceOverview`]
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
    pub struct EvidenceOverviewGet {}

    /// Fetch on-demand change progress (`provable show change --json`, `provable.change.v2`).
    /// Refused while the host holds an exclusive machine lock (`machine.held` non-empty).
    /// → [`ChangeDetail`]
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct EvidenceChangeGet {
        pub folder: String,
        #[serde(default)]
        pub target: Option<String>,
    }

    /// Fetch on-demand judgement & evidence chain (`provable show evidence --json`,
    /// `provable.evidence.v1`). Refused while the host holds an exclusive machine lock.
    /// → [`EvidenceDetail`]
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct EvidenceDetailGet {
        pub folder: String,
        pub target: String,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct EvidenceReason {
        #[serde(default)]
        pub kind: String,
        #[serde(default)]
        pub text: String,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct DeploymentRow {
        pub name: String,
        #[serde(default)]
        pub repository: Option<String>,
        pub target: String,
        pub commit: String,
        pub in_place: bool,
        #[serde(default)]
        pub wanted: Option<String>,
        #[serde(default)]
        pub waiting_why: Option<String>,
        #[serde(default)]
        pub waiting_since: Option<String>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct TargetRow {
        pub target: String,
        pub level: String,
        pub commit: String,
        pub at: String,
        #[serde(default)]
        pub behind: Vec<String>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct TakeRow {
        #[serde(default)]
        pub input: String,
        #[serde(default)]
        pub level: String,
        #[serde(default)]
        pub commit: String,
        #[serde(default)]
        pub ended: String,
        #[serde(default)]
        pub at: String,
        #[serde(default)]
        pub said: String,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct RepoOverviewRow {
        pub folder: String,
        pub name: String,
        pub level: String,
        pub updated_at: String,
        pub checks_ok: u32,
        pub checks_attention: u32,
        pub checks_failing: u32,
        pub running_count: u32,
        #[serde(default)]
        pub targets: Vec<TargetRow>,
        #[serde(default)]
        pub takes: Vec<TakeRow>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct EvidenceOverview {
        pub schema: String,
        pub at: String,
        pub level: String,
        #[serde(default)]
        pub reasons: Vec<EvidenceReason>,
        #[serde(default)]
        pub held: Vec<String>,
        #[serde(default)]
        pub waiting: Vec<String>,
        #[serde(default)]
        pub deploying: Vec<DeploymentRow>,
        #[serde(default)]
        pub repositories: Vec<RepoOverviewRow>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct StagePartRow {
        #[serde(default)]
        pub who: String,
        #[serde(default)]
        pub state: String,
        #[serde(default)]
        pub at: Option<String>,
        #[serde(default)]
        pub said: String,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct StageRow {
        #[serde(default)]
        pub stage: String,
        #[serde(default)]
        pub state: String,
        #[serde(default)]
        pub said: String,
        #[serde(default)]
        pub parts: Vec<StagePartRow>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct ChangeDetail {
        pub schema: String,
        #[serde(default)]
        pub folder: String,
        #[serde(default)]
        pub target: String,
        #[serde(default)]
        pub commit: String,
        #[serde(default)]
        pub subject: String,
        #[serde(default)]
        pub stands: String,
        #[serde(default)]
        pub stages: Vec<StageRow>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct ChannelEvidence {
        #[serde(default)]
        pub at: Option<String>,
        #[serde(default)]
        pub names: Option<String>,
        #[serde(default)]
        pub signed: bool,
        #[serde(default)]
        pub signed_by: Vec<String>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct RequirementRow {
        pub name: String,
        pub met: bool,
        pub said: String,
        #[serde(default)]
        pub confined: Option<String>,
        #[serde(default)]
        pub signed_by: Option<String>,
        #[serde(default)]
        pub run: Option<String>,
        #[serde(default)]
        pub newest_failed: Option<bool>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct EvidenceDetail {
        pub schema: String,
        pub folder: String,
        pub target: String,
        pub commit: String,
        pub complete: bool,
        pub admitted: bool,
        #[serde(default)]
        pub admission: Option<String>,
        #[serde(default)]
        pub admission_commit: Option<String>,
        pub require_confined: bool,
        #[serde(default)]
        pub gaps: Vec<String>,
        #[serde(default)]
        pub channel: Option<ChannelEvidence>,
        #[serde(default)]
        pub requirements: Vec<RequirementRow>,
    }
}
