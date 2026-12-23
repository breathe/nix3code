//! What clients see: the folds of the event log, as the store's projections hold them.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::event::{ItemKind, Outcome, Sender, ToolCall};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Project {
    pub id: String,
    pub path: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Account {
    pub id: String,
    pub provider: String,
    pub label: String,
    pub config_dir: String,
    /// Whether the provider says this login is signed in; `None` until it has been asked.
    #[serde(default)]
    pub signed_in: Option<bool>,
    #[serde(default)]
    pub email: Option<String>,
    /// The authorization domain this login belongs to, if any.
    #[serde(default)]
    pub domain_id: Option<String>,
}

/// An authorization domain: the logins, directories and credentials that go together, so
/// that work for one party never runs with another's (see `docs/decisions.md`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Domain {
    pub id: String,
    pub name: String,
    /// A thread belongs to the domain whose root holds its directory (the deepest, when
    /// roots nest).
    pub roots: Vec<String>,
    /// The credentials its agents are given, and nothing else of the machine's.
    #[serde(default)]
    pub authorities: Vec<DomainAuthority>,
}

/// A credential a domain's agents are given: an authority by the name the machine has it
/// under, and the family of tools it is for, which decides how it reaches them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DomainAuthority {
    pub name: String,
    /// "ssh", "git", "aws", "kubernetes", "github", "gcloud" or "docker".
    pub family: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadStatus {
    Idle,
    Running,
    /// Running, and an approval is open.
    Waiting,
}

fn default_permission_mode() -> String {
    "default".into()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Thread {
    pub id: String,
    pub project_id: String,
    pub account_id: String,
    pub title: String,
    pub model: String,
    #[serde(default = "default_permission_mode")]
    pub permission_mode: String,
    pub provider_session_id: String,
    /// Extra directories the agent may work in, beside the project's.
    #[serde(default)]
    pub add_dirs: Vec<String>,
    /// The git worktree the thread's agent works in, when it has one of its own.
    #[serde(default)]
    pub worktree: Option<Worktree>,
    /// Parent thread when this thread was delegated by another thread.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_thread_id: Option<String>,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub archived: bool,
    pub status: ThreadStatus,
    pub active_turn_id: Option<String>,
    /// Approvals waiting on the user.
    pub pending_requests: u32,
    /// The seq of the last event in this thread.
    pub last_seq: u64,
    pub created_at: i64,
    pub updated_at: i64,
}

/// One accepted review. The binding starts as the message ID and follows
/// the reviewing turn through any restart continuations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingReview {
    pub caller: String,
    pub reviewer: String,
    pub message: String,
    pub binding: String,
}

/// The sidebar: everything except thread contents.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Shell {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reviews: Vec<PendingReview>,
    pub seq: u64,
    pub projects: Vec<Project>,
    pub accounts: Vec<Account>,
    #[serde(default)]
    pub domains: Vec<Domain>,
    /// Most recently updated first.
    pub threads: Vec<Thread>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnStatus {
    Running,
    Completed,
    Interrupted,
    Failed,
}

impl From<Outcome> for TurnStatus {
    fn from(o: Outcome) -> Self {
        match o {
            Outcome::Completed => TurnStatus::Completed,
            Outcome::Interrupted => TurnStatus::Interrupted,
            Outcome::Failed => TurnStatus::Failed,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Turn {
    pub id: String,
    pub ordinal: u32,
    pub status: TurnStatus,
    /// The turn this one continues after a restart.
    pub continues: Option<String>,
    /// What prompted the agent to start this turn itself; `None` for a turn the user started.
    #[serde(default)]
    pub origin: Option<String>,
    /// Server-stamped provenance of whoever prompted this turn (`None` means the user).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender: Option<Sender>,
    pub cause: Option<String>,
    pub error: Option<String>,
    pub cost_usd: Option<f64>,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    /// What the turn changed, once captured; `None` while it runs, and for a thread whose
    /// directory is not in a git repository.
    #[serde(default)]
    pub checkpoint: Option<Checkpoint>,
    /// True once a rollback restored the working directory to before this turn's changes.
    #[serde(default)]
    pub rolled_back: bool,
}

/// A git worktree made for one thread, on a branch of its own.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Worktree {
    pub path: String,
    pub branch: String,
    /// The commit it was made from.
    pub base: String,
}

/// A turn's snapshots of the working directory, as commits on hidden refs, and the files
/// that differ between them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Checkpoint {
    /// Taken as the turn started; for a turn a restart cut short, the previous turn's
    /// `after`, and `None` when there is none.
    pub before: Option<String>,
    pub after: String,
    pub files: Vec<FileChange>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileChange {
    pub path: String,
    /// Where it was before, for a rename.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_path: Option<String>,
    pub change: Change,
    /// Lines added and removed; `None` for a binary file.
    pub added: Option<u32>,
    pub removed: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Change {
    Added,
    Modified,
    Deleted,
    Renamed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemStatus {
    Streaming,
    Done,
    Aborted,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Item {
    pub id: String,
    pub turn_id: String,
    /// Position in the thread, from 1.
    pub ordinal: u32,
    pub kind: ItemKind,
    pub status: ItemStatus,
    pub text: String,
    pub tool: Option<ToolCall>,
    pub result: Option<Value>,
    pub is_error: bool,
    /// Server-stamped provenance for prompt items (`None` means the user).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender: Option<Sender>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestStatus {
    Pending,
    Allowed,
    Denied,
    Expired,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub id: String,
    pub turn_id: String,
    pub item_id: Option<String>,
    pub tool_name: String,
    pub input: Value,
    pub description: Option<String>,
    pub status: RequestStatus,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThreadDetail {
    pub thread: Thread,
    pub turns: Vec<Turn>,
    /// In thread order.
    pub items: Vec<Item>,
    pub requests: Vec<Request>,
    /// Messages waiting for the running turn to end, oldest first.
    #[serde(default)]
    pub queued: Vec<QueuedMessage>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueuedMessage {
    pub id: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender: Option<Sender>,
}

impl Shell {
    /// The domain a directory belongs to: the one with the deepest root that is the
    /// directory or holds it. `None`: it belongs to no domain.
    pub fn domain_of(&self, path: &str) -> Option<&Domain> {
        let path = std::path::Path::new(path);
        self.domains
            .iter()
            .flat_map(|d| d.roots.iter().map(move |r| (d, std::path::Path::new(r))))
            .filter(|(_, root)| path.starts_with(root))
            .max_by_key(|(_, root)| root.components().count())
            .map(|(d, _)| d)
    }
}
