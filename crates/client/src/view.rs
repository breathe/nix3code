//! Platform-neutral view models shared by every native client (SwiftUI via `nc-ffi`, and Iced
//! directly). All presentation decisions — tool summaries, result text, markdown parsing, diff
//! line parsing, path shortening, and catalog name lookup — live here so UI layers stay thin.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64_STD;
use nc_protocol::wire::ops;
use nc_protocol::{Event, ItemKind, ItemStatus, RequestStatus, ThreadStatus, TurnStatus};
use serde_json::Value;

use crate::Connection;

#[derive(Debug, Clone, PartialEq)]
pub struct HostView {
    pub id: String,
    /// What the server calls itself.
    pub name: String,
    /// `host:port`.
    pub address: String,
    pub connection: ConnectionView,
    /// What it can run; `None` until it has answered once.
    pub catalog: Option<CatalogView>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionState {
    Offline,
    Connecting,
    Online,
    Refused,
}

impl From<Connection> for ConnectionState {
    fn from(c: Connection) -> Self {
        match c {
            Connection::Offline => ConnectionState::Offline,
            Connection::Connecting => ConnectionState::Connecting,
            Connection::Online => ConnectionState::Online,
            Connection::Refused => ConnectionState::Refused,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ConnectionView {
    pub state: ConnectionState,
    pub message: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ShellView {
    pub projects: Vec<ProjectView>,
    pub accounts: Vec<AccountView>,
    pub domains: Vec<DomainView>,
    /// Pinned first, then most recently active first.
    pub threads: Vec<ThreadRow>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProjectView {
    pub id: String,
    pub host_id: String,
    pub name: String,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AccountView {
    pub requires_import: bool,
    pub id: String,
    pub host_id: String,
    /// The provider kind, as in the catalog: "claude", "antigravity".
    pub provider: String,
    /// The login's name: "work".
    pub label: String,
    /// "Claude (work)".
    pub name: String,
    /// False when the provider says this login is signed out, so threads can't run with it.
    /// A login that hasn't been checked yet counts as signed in.
    pub signed_in: bool,
    pub email: Option<String>,
    /// The authorization domain the login belongs to, if any.
    pub domain_id: Option<String>,
}

impl ShellView {
    /// Match the server's deepest path-component root, including unassigned
    /// folders. Never offer an account for a mixed-domain draft.
    pub fn eligible_accounts(&self, host: &str, path: &str, extra: &[String]) -> Vec<&AccountView> {
        let domain = |path: &str| {
            let path = std::path::Path::new(path);
            if !path.is_absolute()
                || path
                    .components()
                    .any(|c| c == std::path::Component::ParentDir)
            {
                return None;
            }
            Some(
                self.domains
                    .iter()
                    .filter(|d| d.host_id == host)
                    .flat_map(|d| d.roots.iter().map(move |r| (d, std::path::Path::new(r))))
                    .filter(|(_, root)| path.starts_with(root))
                    .max_by_key(|(_, root)| root.components().count())
                    .map(|(d, _)| d.id.as_str()),
            )
        };
        let Some(primary) = domain(path) else {
            return vec![];
        };
        if extra.iter().any(|p| domain(p) != Some(primary)) {
            return vec![];
        }
        self.accounts
            .iter()
            .filter(|a| a.host_id == host && a.domain_id.as_deref() == primary)
            .collect()
    }
}

/// An authorization domain on a host: the logins, directories and credentials that go together.
#[derive(Debug, Clone, PartialEq)]
pub struct DomainView {
    pub id: String,
    pub host_id: String,
    pub name: String,
    /// The directories whose threads belong to it.
    pub roots: Vec<String>,
    /// The credentials its agents are given, and nothing else of the host's.
    pub authorities: Vec<AuthorityView>,
}

/// A credential a domain's agents are given: the name the host has it under, and the family
/// of tools it is for ("ssh", "git", "aws", "kubernetes", "github", "gcloud", "docker").
#[derive(Debug, Clone, PartialEq)]
pub struct AuthorityView {
    pub name: String,
    pub family: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DomainCheckView {
    pub authorities: Vec<AuthorityStateView>,
    /// Authorities the host has for this domain, whether the domain names them or not.
    pub available: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AuthorityStateView {
    pub name: String,
    pub family: String,
    pub had: bool,
    /// The chain it stands on when had; why not when not.
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CatalogView {
    /// The server's host name.
    pub host: String,
    /// Active OS confinement boundary on this host (`"macos-seatbelt"`, `"linux-bwrap"`,
    /// or `"unconfined"`).
    pub confinement: String,
    /// True when domains and accounts are managed declaratively via `nix3code.server.v1`.
    pub managed: bool,
    pub providers: Vec<ProviderView>,
}

/// One server declared in `~/.config/nix3code/client.json` (`nix3code.client.v1`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclaredHost {
    pub name: String,
    pub address: String,
}

/// Declarative client host configuration loaded on startup.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DeclaredHostsView {
    pub managed: bool,
    pub hosts: Vec<DeclaredHost>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProviderView {
    pub kind: String,
    pub name: String,
    pub default_model: String,
    pub models: Vec<ModelView>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ModelView {
    pub id: String,
    pub name: String,
    pub description: String,
    pub supports_auto_mode: Option<bool>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DirListingView {
    pub path: String,
    /// The path with the home directory as `~`.
    pub display: String,
    pub parent: Option<String>,
    pub home: String,
    pub dirs: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FileReadView {
    pub path: String,
    pub content: String,
    pub total_lines: u32,
    pub start_line: u32,
    pub end_line: u32,
    pub truncated: bool,
    pub binary: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalStateView {
    Running,
    Exited,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TerminalInfoView {
    pub id: String,
    pub host_id: String,
    pub thread_id: Option<String>,
    pub cwd: String,
    pub shell: String,
    pub cols: u16,
    pub rows: u16,
    pub state: TerminalStateView,
    pub exit_code: Option<i32>,
    pub exit_signal: Option<i32>,
    /// Human-readable status, e.g. "Running", "Exited (0)", "Killed (SIG 9)".
    pub status_label: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TerminalView {
    pub info: TerminalInfoView,
    /// ANSI-stripped, line-normalized readable output.
    pub text: String,
    /// Raw scrollback bytes (standard base64) for full terminal emulators.
    pub raw_b64: String,
}

/// A provider sign-in challenge: `user_code == None` means paste the code from the browser
/// (Claude, Antigravity); `user_code == Some(code)` means enter `code` on `url` (Codex).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginChallenge {
    pub url: String,
    pub user_code: Option<String>,
}

/// A file or image attached to a composer message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentInput {
    pub name: String,
    pub mime_type: String,
    pub data_b64: String,
}

/// A thread to start: where, who, which model, and its first message.
#[derive(Debug, Clone, PartialEq)]
pub struct NewThread {
    pub host_id: String,
    pub path: String,
    pub add_dirs: Vec<String>,
    pub account_id: String,
    pub model: String,
    pub text: String,
    /// In a git worktree of its own, on a new branch.
    pub worktree: bool,
    /// `"plan"`, `"default"`, `"acceptEdits"`, `"auto"`, or `"bypassPermissions"`.
    pub permission_mode: String,
}

/// Where and with what a thread runs, in words.
#[derive(Debug, Clone, PartialEq)]
pub struct ThreadInfo {
    pub host_id: String,
    pub host_name: String,
    pub project_name: String,
    pub project_path: String,
    pub add_dirs: Vec<String>,
    pub account_id: String,
    /// "Claude (work)".
    pub account_name: String,
    pub model: String,
    /// "Haiku 5.5", or the model's id when the catalog doesn't know it.
    pub model_name: String,
    /// `"plan"`, `"default"`, `"acceptEdits"`, `"auto"`, or `"bypassPermissions"`.
    pub permission_mode: String,
    /// The branch of the thread's own worktree, when it has one.
    pub branch: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadState {
    Idle,
    Running,
    /// An approval is waiting.
    Waiting,
}

/// A one-shot peer request, shown at both ends until its terminal event.
#[derive(Debug, Clone, PartialEq)]
pub struct ReviewLink {
    pub message_id: String,
    pub thread_id: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ThreadRow {
    pub reviews: Vec<ReviewLink>,
    pub id: String,
    pub title: String,
    pub info: ThreadInfo,
    pub state: ThreadState,
    pub pending_requests: u32,
    pub pinned: bool,
    pub archived: bool,
    /// Unix ms.
    pub updated_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnState {
    Running,
    Completed,
    Interrupted,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnErrorKind {
    None,
    AuthExpired,
    RateLimited,
    Overloaded,
    Other,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TurnView {
    pub id: String,
    pub ordinal: u32,
    pub state: TurnState,
    /// Why the turn began, when the user didn't start it: the server continuing after a
    /// restart, or the agent reacting to a background command.
    pub heading: Option<String>,
    /// What ended it, in words, when it didn't simply complete.
    pub note: Option<String>,
    /// Classified error category for actionable UI notices.
    pub error_kind: TurnErrorKind,
    /// Unix ms.
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub cost_usd: Option<f64>,
    /// What the turn changed in the working directory; `None` when it changed nothing, or
    /// nothing is known yet.
    pub changes: Option<ChangesView>,
    /// True when the turn has a pre-turn snapshot that can be restored.
    pub can_rollback: bool,
    /// True once a rollback restored the working directory to before this turn's changes.
    pub rolled_back: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChangesView {
    /// "3 files changed".
    pub summary: String,
    pub added: u32,
    pub removed: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileChangeKind {
    Added,
    Modified,
    Deleted,
    Renamed,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FileDiffView {
    pub path: String,
    /// Where it was before, for a rename.
    pub old_path: Option<String>,
    pub change: FileChangeKind,
    /// `None` for a binary file.
    pub added: Option<u32>,
    pub removed: Option<u32>,
    pub lines: Vec<DiffLineView>,
    /// The patch was too large to show; only its counts are known.
    pub too_large: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffLineKind {
    Hunk,
    Context,
    Added,
    Removed,
    Note,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DiffLineView {
    pub kind: DiffLineKind,
    pub text: String,
    /// Its number in the file before and after.
    pub old: Option<u32>,
    pub new: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemKindView {
    User,
    Assistant,
    Thinking,
    Tool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemState {
    Streaming,
    Done,
    Aborted,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ItemView {
    pub id: String,
    pub turn_id: String,
    pub kind: ItemKindView,
    pub state: ItemState,
    /// Markdown for assistant text; plain for the rest.
    pub text: String,
    /// Assistant text, parsed: draw these instead of `text`. Empty for other kinds.
    pub blocks: Vec<MdBlock>,
    pub tool_name: Option<String>,
    /// One line about the call: the file, the command, the pattern.
    pub tool_summary: Option<String>,
    /// The call's input, pretty-printed JSON.
    pub tool_input: Option<String>,
    /// The tool's result as text.
    pub result: Option<String>,
    pub is_error: bool,
    /// Server-stamped origin when this prompt came from another agent thread rather than a human.
    pub sender_label: Option<String>,
    /// True when this item is a Codex guardian denial that the human can explicitly override.
    pub can_override_guardian: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestState {
    Pending,
    Allowed,
    Denied,
    Expired,
}

#[derive(Debug, Clone, PartialEq)]
pub struct QuestionOptionView {
    pub label: String,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct QuestionView {
    pub header: String,
    pub question: String,
    pub multi_select: bool,
    pub options: Vec<QuestionOptionView>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SecretPromptView {
    pub name: String,
    pub prompt: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RequestView {
    pub id: String,
    pub item_id: Option<String>,
    pub tool_name: String,
    pub summary: String,
    pub input: String,
    /// Populated when `tool_name == "AskUserQuestion"` and the input carries structured choices.
    pub questions: Vec<QuestionView>,
    /// Populated when `tool_name == "RequestSecret"` (in-memory interactive secret prompt).
    pub secret_prompt: Option<SecretPromptView>,
    pub state: RequestState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashCommandView {
    pub name: String,
    pub usage: String,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashAction {
    SetMode { mode: String },
    Rename { title: String },
    Pin { pinned: bool },
    Archive,
    OpenTerminal,
    Interrupt,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ThreadView {
    pub admissions: Vec<String>,
    pub id: String,
    pub title: String,
    pub info: ThreadInfo,
    pub state: ThreadState,
    pub pinned: bool,
    pub archived: bool,
    pub turns: Vec<TurnView>,
    pub items: Vec<ItemView>,
    pub requests: Vec<RequestView>,
    /// Messages sent during the running turn, waiting to be the next turns; oldest first.
    pub queued: Vec<QueuedView>,
}

/// Same presentation model as [`ThreadView`], sharing finalized [`ItemView`]s via [`Arc`] so
/// native Rust clients avoid cloning and re-parsing thousands of items on each streaming delta.
#[derive(Debug, Clone, PartialEq)]
pub struct SharedThreadView {
    pub admissions: Vec<String>,
    pub id: String,
    pub title: String,
    pub info: ThreadInfo,
    pub state: ThreadState,
    pub pinned: bool,
    pub archived: bool,
    pub turns: Vec<TurnView>,
    pub items: Vec<Arc<ItemView>>,
    pub requests: Vec<RequestView>,
    pub queued: Vec<QueuedView>,
}

impl SharedThreadView {
    /// Materialize an owned [`ThreadView`] (used by UniFFI and callers that want owned items).
    pub fn to_thread_view(&self) -> ThreadView {
        ThreadView {
            admissions: self.admissions.clone(),
            id: self.id.clone(),
            title: self.title.clone(),
            info: self.info.clone(),
            state: self.state,
            pinned: self.pinned,
            archived: self.archived,
            turns: self.turns.clone(),
            items: self.items.iter().map(|i| (**i).clone()).collect(),
            requests: self.requests.clone(),
            queued: self.queued.clone(),
        }
    }
}

struct CachedItem {
    kind: ItemKind,
    status: ItemStatus,
    text_len: usize,
    has_tool: bool,
    has_result: bool,
    is_error: bool,
    sender: Option<nc_protocol::Sender>,
    view: Arc<ItemView>,
}

/// Per-thread cache of finalized [`ItemView`]s. Streaming items are always rebuilt freshly so
/// live deltas are never stale, while finished items reuse their parsed Markdown and formatted
/// tool JSON across streaming ticks.
#[derive(Default)]
pub struct ItemViewCache {
    entries: HashMap<String, CachedItem>,
}

impl ItemViewCache {
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    pub fn invalidate(&mut self, item_id: &str) {
        self.entries.remove(item_id);
    }

    /// Drop cached entries affected by a logged thread event.
    pub fn apply_event(&mut self, event: &Event) {
        match event {
            Event::ItemStarted { item_id, .. }
            | Event::ItemTextAppended { item_id, .. }
            | Event::ItemFinished { item_id, .. }
            | Event::ToolResultRecorded { item_id, .. } => {
                self.entries.remove(item_id);
            }
            _ => {}
        }
    }

    pub fn get_or_build(
        &mut self,
        item: &nc_protocol::Item,
        live_suffix: Option<&str>,
    ) -> Arc<ItemView> {
        let has_live = live_suffix.is_some_and(|s| !s.is_empty());
        if item.status == ItemStatus::Streaming || has_live {
            return Arc::new(item_view(item, live_suffix));
        }
        if let Some(cached) = self.entries.get(&item.id)
            && cached.kind == item.kind
            && cached.status == item.status
            && cached.text_len == item.text.len()
            && cached.has_tool == item.tool.is_some()
            && cached.has_result == item.result.is_some()
            && cached.is_error == item.is_error
            && cached.sender == item.sender
        {
            return Arc::clone(&cached.view);
        }
        let built = Arc::new(item_view(item, None));
        self.entries.insert(
            item.id.clone(),
            CachedItem {
                kind: item.kind,
                status: item.status,
                text_len: item.text.len(),
                has_tool: item.tool.is_some(),
                has_result: item.result.is_some(),
                is_error: item.is_error,
                sender: item.sender.clone(),
                view: Arc::clone(&built),
            },
        );
        built
    }

    fn prune(&mut self, items: &[nc_protocol::Item]) {
        if self.entries.len() > items.len().saturating_add(64) {
            let live_ids: HashSet<&str> = items.iter().map(|i| i.id.as_str()).collect();
            self.entries.retain(|k, _| live_ids.contains(k.as_str()));
        }
    }
}

pub fn item_view(i: &nc_protocol::Item, live_suffix: Option<&str>) -> ItemView {
    let text = match live_suffix {
        Some(extra) if !extra.is_empty() && i.status == ItemStatus::Streaming => {
            let mut s = String::with_capacity(i.text.len() + extra.len());
            s.push_str(&i.text);
            s.push_str(extra);
            s
        }
        _ => i.text.clone(),
    };
    let blocks = if i.kind == ItemKind::AssistantText {
        markdown(&text)
    } else {
        vec![]
    };
    ItemView {
        id: i.id.clone(),
        turn_id: i.turn_id.clone(),
        kind: match i.kind {
            ItemKind::UserText => ItemKindView::User,
            ItemKind::AssistantText => ItemKindView::Assistant,
            ItemKind::Thinking => ItemKindView::Thinking,
            ItemKind::ToolCall => ItemKindView::Tool,
        },
        state: match i.status {
            ItemStatus::Streaming => ItemState::Streaming,
            ItemStatus::Done => ItemState::Done,
            ItemStatus::Aborted => ItemState::Aborted,
        },
        text,
        blocks,
        tool_name: i.tool.as_ref().map(|t| t.name.clone()),
        tool_summary: i.tool.as_ref().map(|t| tool_summary(&t.name, &t.input)),
        tool_input: i.tool.as_ref().map(|t| pretty(&t.input)),
        result: i.result.as_ref().map(result_text),
        is_error: i.is_error,
        sender_label: match &i.sender {
            Some(nc_protocol::Sender::Agent { thread_id, title }) => {
                let name = if title.is_empty() {
                    thread_id.as_str()
                } else {
                    title.as_str()
                };
                Some(format!("Agent: {name}"))
            }
            _ => None,
        },
        can_override_guardian: i.is_error
            && i.tool
                .as_ref()
                .is_some_and(|t| t.name == "AutoReview" && t.input.get("guardianEvent").is_some()),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct QueuedView {
    pub id: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum MdKind {
    Paragraph,
    Heading {
        level: u8,
    },
    Code {
        language: Option<String>,
    },
    ListItem {
        marker: String,
    },
    Rule,
    /// The cells are in `cells`, row by row, the header row first.
    Table {
        columns: u32,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct MdBlock {
    pub kind: MdKind,
    /// List nesting.
    pub depth: u32,
    pub quoted: bool,
    pub spans: Vec<MdSpan>,
    /// A code block's text.
    pub code: String,
    /// A table's cells.
    pub cells: Vec<Vec<MdSpan>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MdSpan {
    pub text: String,
    pub bold: bool,
    pub italic: bool,
    pub code: bool,
    pub strike: bool,
    pub link: Option<String>,
}

pub fn catalog_view(c: &ops::CatalogReply) -> CatalogView {
    CatalogView {
        host: c.host.clone(),
        confinement: c.confinement.clone(),
        managed: c.managed,
        providers: c
            .providers
            .iter()
            .map(|p| ProviderView {
                kind: p.kind.clone(),
                name: p.name.clone(),
                default_model: p.default_model.clone(),
                models: p
                    .models
                    .iter()
                    .map(|m| ModelView {
                        id: m.id.clone(),
                        name: m.name.clone(),
                        description: m.description.clone(),
                        supports_auto_mode: m.supports_auto_mode,
                    })
                    .collect(),
            })
            .collect(),
    }
}

pub fn dir_listing_view(l: ops::DirListing) -> DirListingView {
    DirListingView {
        display: tilde(&l.path, &l.home),
        path: l.path,
        parent: l.parent,
        home: l.home,
        dirs: l.dirs,
    }
}

pub fn file_read_view(r: ops::FileReadReply) -> FileReadView {
    FileReadView {
        path: r.path,
        content: r.content,
        total_lines: r.total_lines,
        start_line: r.start_line,
        end_line: r.end_line,
        truncated: r.truncated,
        binary: r.binary,
    }
}

pub fn terminal_info_view(host_id: &str, info: ops::TerminalInfo) -> TerminalInfoView {
    let (state, exit_code, exit_signal, status_label) = match info.status {
        ops::TerminalStatus::Running => (TerminalStateView::Running, None, None, "Running".into()),
        ops::TerminalStatus::Exited { code, signal } => {
            let label = match (code, signal) {
                (Some(c), _) => format!("Exited ({c})"),
                (None, Some(s)) => format!("Killed (signal {s})"),
                (None, None) => "Exited".into(),
            };
            (TerminalStateView::Exited, code, signal, label)
        }
    };
    TerminalInfoView {
        id: info.terminal_id,
        host_id: host_id.to_owned(),
        thread_id: info.thread_id,
        cwd: info.cwd,
        shell: info.shell,
        cols: info.cols,
        rows: info.rows,
        state,
        exit_code,
        exit_signal,
        status_label,
    }
}

pub fn terminal_view(host_id: &str, info: ops::TerminalInfo, raw: &[u8]) -> TerminalView {
    TerminalView {
        info: terminal_info_view(host_id, info),
        text: crate::term::render_plain(raw),
        raw_b64: B64_STD.encode(raw),
    }
}

pub fn domain_check_view(checked: ops::DomainChecked) -> DomainCheckView {
    DomainCheckView {
        authorities: checked
            .authorities
            .into_iter()
            .map(|a| AuthorityStateView {
                name: a.name,
                family: a.family,
                had: a.had,
                detail: a.detail,
            })
            .collect(),
        available: checked.available,
    }
}

pub fn file_diff_view(f: ops::FileDiff) -> FileDiffView {
    use crate::diff::LineKind;
    let lines = f
        .patch
        .as_deref()
        .map(crate::diff::lines)
        .unwrap_or_default()
        .into_iter()
        .map(|l| DiffLineView {
            kind: match l.kind {
                LineKind::Hunk => DiffLineKind::Hunk,
                LineKind::Context => DiffLineKind::Context,
                LineKind::Added => DiffLineKind::Added,
                LineKind::Removed => DiffLineKind::Removed,
                LineKind::Note => DiffLineKind::Note,
            },
            text: l.text,
            old: l.old,
            new: l.new,
        })
        .collect();
    FileDiffView {
        too_large: f.patch.is_none(),
        path: f.change.path,
        old_path: f.change.old_path,
        change: match f.change.change {
            nc_protocol::Change::Added => FileChangeKind::Added,
            nc_protocol::Change::Modified => FileChangeKind::Modified,
            nc_protocol::Change::Deleted => FileChangeKind::Deleted,
            nc_protocol::Change::Renamed => FileChangeKind::Renamed,
        },
        added: f.change.added,
        removed: f.change.removed,
        lines,
    }
}

fn review_links(shell: &nc_protocol::Shell) -> HashMap<&str, Vec<ReviewLink>> {
    let mut links = HashMap::new();
    if shell.reviews.is_empty() {
        return links;
    }
    let threads: HashMap<_, _> = shell
        .threads
        .iter()
        .filter(|t| !t.archived)
        .map(|t| (t.id.as_str(), t))
        .collect();
    for request in &shell.reviews {
        let (Some(caller), Some(peer)) = (
            threads.get(request.caller.as_str()),
            threads.get(request.reviewer.as_str()),
        ) else {
            continue;
        };
        let phase = if request.binding == request.message {
            "Queued"
        } else if peer.active_turn_id.as_ref() != Some(&request.binding) {
            "Interrupted"
        } else if peer.pending_requests > 0 {
            "Needs approval"
        } else {
            "In progress"
        };
        for (from, to, direction) in [(caller, peer, "Review by"), (peer, caller, "Review for")] {
            links
                .entry(from.id.as_str())
                .or_insert_with(Vec::new)
                .push(ReviewLink {
                    message_id: request.message.clone(),
                    thread_id: to.id.clone(),
                    label: format!("{phase} · {direction} {}", to.title),
                });
        }
    }
    links
}

pub fn shell_view(
    s: &nc_protocol::Shell,
    host_id: &str,
    host_name: &str,
    catalog: Option<&ops::CatalogReply>,
) -> ShellView {
    let mut links = review_links(s);
    ShellView {
        threads: s
            .threads
            .iter()
            .map(|t| ThreadRow {
                reviews: links.remove(t.id.as_str()).unwrap_or_default(),
                id: t.id.clone(),
                title: t.title.clone(),
                info: thread_info(t, Some(s), host_id, host_name, catalog),
                state: thread_state(t.status),
                pending_requests: t.pending_requests,
                pinned: t.pinned,
                archived: t.archived,
                updated_at: t.updated_at,
            })
            .collect(),
        projects: s
            .projects
            .iter()
            .map(|p| ProjectView {
                id: p.id.clone(),
                host_id: host_id.to_owned(),
                name: p.name.clone(),
                path: p.path.clone(),
            })
            .collect(),
        accounts: s
            .accounts
            .iter()
            .filter(|a| {
                catalog
                    .and_then(|c| c.subscription_ids.as_ref())
                    .is_none_or(|ids| ids.contains(&a.id))
            })
            .map(|a| AccountView {
                requires_import: catalog.is_some_and(|c| c.import_ids.contains(&a.id)),
                id: a.id.clone(),
                host_id: host_id.to_owned(),
                provider: a.provider.clone(),
                label: a.label.clone(),
                name: account_name(a, catalog),
                signed_in: a.signed_in.unwrap_or(true),
                email: a.email.clone(),
                domain_id: a.domain_id.clone(),
            })
            .collect(),
        domains: s
            .domains
            .iter()
            .map(|d| DomainView {
                id: d.id.clone(),
                host_id: host_id.to_owned(),
                name: d.name.clone(),
                roots: d.roots.clone(),
                authorities: d
                    .authorities
                    .iter()
                    .map(|a| AuthorityView {
                        name: a.name.clone(),
                        family: a.family.clone(),
                    })
                    .collect(),
            })
            .collect(),
    }
}

pub fn thread_view_cached(
    d: &nc_protocol::ThreadDetail,
    live: &HashMap<String, String>,
    cache: &mut ItemViewCache,
    shell: Option<&nc_protocol::Shell>,
    host_id: &str,
    host_name: &str,
    catalog: Option<&ops::CatalogReply>,
) -> SharedThreadView {
    cache.prune(&d.items);
    SharedThreadView {
        admissions: vec![],
        id: d.thread.id.clone(),
        title: d.thread.title.clone(),
        info: thread_info(&d.thread, shell, host_id, host_name, catalog),
        state: thread_state(d.thread.status),
        pinned: d.thread.pinned,
        archived: d.thread.archived,
        turns: d
            .turns
            .iter()
            .map(|t| TurnView {
                id: t.id.clone(),
                ordinal: t.ordinal,
                state: match t.status {
                    TurnStatus::Running => TurnState::Running,
                    TurnStatus::Completed => TurnState::Completed,
                    TurnStatus::Interrupted => TurnState::Interrupted,
                    TurnStatus::Failed => TurnState::Failed,
                },
                heading: t.origin.clone().or_else(|| {
                    t.continues
                        .is_some()
                        .then(|| "Continued after the server restarted".to_owned())
                }),
                note: turn_note(t),
                error_kind: classify_turn_error(t),
                started_at: t.started_at,
                ended_at: t.ended_at,
                cost_usd: t.cost_usd,
                changes: t.checkpoint.as_ref().and_then(changes_view),
                can_rollback: t
                    .checkpoint
                    .as_ref()
                    .and_then(|c| c.before.as_ref())
                    .is_some(),
                rolled_back: t.rolled_back,
            })
            .collect(),
        items: d
            .items
            .iter()
            .map(|i| {
                let suffix = (i.status == ItemStatus::Streaming)
                    .then(|| live.get(&i.id).map(String::as_str))
                    .flatten();
                cache.get_or_build(i, suffix)
            })
            .collect(),
        requests: d
            .requests
            .iter()
            .map(|r| RequestView {
                id: r.id.clone(),
                item_id: r.item_id.clone(),
                tool_name: r.tool_name.clone(),
                summary: r
                    .description
                    .clone()
                    .unwrap_or_else(|| tool_summary(&r.tool_name, &r.input)),
                input: pretty(&r.input),
                questions: parse_questions(&r.tool_name, &r.input),
                secret_prompt: parse_secret_prompt(&r.tool_name, &r.input),
                state: match r.status {
                    RequestStatus::Pending => RequestState::Pending,
                    RequestStatus::Allowed => RequestState::Allowed,
                    RequestStatus::Denied => RequestState::Denied,
                    RequestStatus::Expired => RequestState::Expired,
                },
            })
            .collect(),
        queued: d
            .queued
            .iter()
            .map(|q| QueuedView {
                id: q.id.clone(),
                text: q.text.clone(),
            })
            .collect(),
    }
}

pub fn thread_view(
    d: nc_protocol::ThreadDetail,
    shell: Option<&nc_protocol::Shell>,
    host_id: &str,
    host_name: &str,
    catalog: Option<&ops::CatalogReply>,
) -> ThreadView {
    thread_view_cached(
        &d,
        &HashMap::new(),
        &mut ItemViewCache::default(),
        shell,
        host_id,
        host_name,
        catalog,
    )
    .to_thread_view()
}

pub fn markdown(text: &str) -> Vec<MdBlock> {
    use crate::markdown::{BlockKind, Span, parse};
    let spans = |spans: Vec<Span>| -> Vec<MdSpan> {
        spans
            .into_iter()
            .map(|s| MdSpan {
                text: s.text,
                bold: s.bold,
                italic: s.italic,
                code: s.code,
                strike: s.strike,
                link: s.link,
            })
            .collect()
    };
    parse(text)
        .into_iter()
        .map(|b| MdBlock {
            kind: match b.kind {
                BlockKind::Paragraph => MdKind::Paragraph,
                BlockKind::Heading { level } => MdKind::Heading { level },
                BlockKind::Code { language } => MdKind::Code { language },
                BlockKind::ListItem { marker } => MdKind::ListItem { marker },
                BlockKind::Rule => MdKind::Rule,
                BlockKind::Table { columns } => MdKind::Table { columns },
            },
            depth: b.depth,
            quoted: b.quoted,
            spans: spans(b.spans),
            code: b.code,
            cells: b.cells.into_iter().map(spans).collect(),
        })
        .collect()
}

pub fn tilde(path: &str, home: &str) -> String {
    match path.strip_prefix(home) {
        Some("") => "~".into(),
        Some(rest) if rest.starts_with('/') => format!("~{rest}"),
        _ => path.to_owned(),
    }
}

/// One line about a tool call, from the input fields that say what it does.
pub fn tool_summary(name: &str, input: &Value) -> String {
    let field = |k: &str| input.get(k).and_then(Value::as_str);
    let line = match name {
        "Bash" => field("command"),
        "Read" | "Write" | "Edit" | "MultiEdit" | "NotebookEdit" => {
            field("file_path").or(field("notebook_path"))
        }
        "Grep" | "Glob" => field("pattern"),
        "WebFetch" => field("url"),
        "WebSearch" => field("query"),
        "Task" | "Agent" => field("description"),
        "AutoReview" | "PermissionMode" => field("summary"),
        _ => None,
    }
    .or_else(|| {
        input
            .as_object()
            .and_then(|o| o.values().find_map(Value::as_str))
    });
    let line = line.unwrap_or_default().lines().next().unwrap_or_default();
    let mut s: String = line.chars().take(120).collect();
    if line.chars().count() > 120 {
        s.push('…');
    }
    s
}

/// A tool result as text: providers send a string, or a list of content blocks.
pub fn result_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        other => other.to_string(),
    }
}

fn thread_state(s: ThreadStatus) -> ThreadState {
    match s {
        ThreadStatus::Idle => ThreadState::Idle,
        ThreadStatus::Running => ThreadState::Running,
        ThreadStatus::Waiting => ThreadState::Waiting,
    }
}

fn provider_name(kind: &str, catalog: Option<&ops::CatalogReply>) -> String {
    catalog
        .and_then(|c| c.providers.iter().find(|p| p.kind == kind))
        .map(|p| p.name.clone())
        .unwrap_or_else(|| {
            let mut c = kind.chars();
            c.next()
                .map(|f| f.to_uppercase().chain(c).collect())
                .unwrap_or_default()
        })
}

fn account_name(a: &nc_protocol::Account, catalog: Option<&ops::CatalogReply>) -> String {
    format!("{} ({})", provider_name(&a.provider, catalog), a.label)
}

fn thread_info(
    t: &nc_protocol::Thread,
    shell: Option<&nc_protocol::Shell>,
    host_id: &str,
    host_name: &str,
    catalog: Option<&ops::CatalogReply>,
) -> ThreadInfo {
    let project = shell.and_then(|s| s.projects.iter().find(|p| p.id == t.project_id));
    let account = shell.and_then(|s| s.accounts.iter().find(|a| a.id == t.account_id));
    let model_name = catalog
        .zip(account)
        .and_then(|(c, a)| c.providers.iter().find(|p| p.kind == a.provider))
        .and_then(|p| p.models.iter().find(|m| m.id == t.model))
        .map(|m| m.name.clone())
        .unwrap_or_else(|| t.model.clone());
    ThreadInfo {
        host_id: host_id.to_owned(),
        host_name: host_name.to_owned(),
        project_name: project.map(|p| p.name.clone()).unwrap_or_default(),
        project_path: project.map(|p| p.path.clone()).unwrap_or_default(),
        add_dirs: t.add_dirs.clone(),
        account_id: t.account_id.clone(),
        account_name: account
            .map(|a| account_name(a, catalog))
            .unwrap_or_default(),
        model: t.model.clone(),
        model_name,
        permission_mode: t.permission_mode.clone(),
        branch: t.worktree.as_ref().map(|w| w.branch.clone()),
    }
}

fn changes_view(c: &nc_protocol::Checkpoint) -> Option<ChangesView> {
    let n = c.files.len();
    if n == 0 {
        return None;
    }
    Some(ChangesView {
        summary: if n == 1 {
            "1 file changed".into()
        } else {
            format!("{n} files changed")
        },
        added: c.files.iter().filter_map(|f| f.added).sum(),
        removed: c.files.iter().filter_map(|f| f.removed).sum(),
    })
}

pub fn classify_turn_error(t: &nc_protocol::Turn) -> TurnErrorKind {
    if t.status != TurnStatus::Failed {
        return TurnErrorKind::None;
    }
    let msg = t.error.as_deref().unwrap_or_default().to_lowercase();
    if msg.contains("401")
        || msg.contains("unauthorized")
        || msg.contains("authentication")
        || msg.contains("not logged in")
        || msg.contains("signed out")
        || msg.contains("invalid api key")
        || msg.contains("oauth")
        || msg.contains("token expired")
    {
        TurnErrorKind::AuthExpired
    } else if msg.contains("429")
        || msg.contains("rate limit")
        || msg.contains("rate_limit")
        || msg.contains("too many requests")
        || msg.contains("quota")
    {
        TurnErrorKind::RateLimited
    } else if msg.contains("529")
        || msg.contains("503")
        || msg.contains("overloaded")
        || msg.contains("temporarily unavailable")
    {
        TurnErrorKind::Overloaded
    } else {
        TurnErrorKind::Other
    }
}

pub fn parse_questions(tool_name: &str, input: &Value) -> Vec<QuestionView> {
    if tool_name != "AskUserQuestion" {
        return vec![];
    }
    let Some(arr) = input.get("questions").and_then(Value::as_array) else {
        return vec![];
    };
    arr.iter()
        .filter_map(|q| {
            let question = q.get("question").and_then(Value::as_str)?.to_owned();
            let header = q
                .get("header")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let multi_select = q
                .get("multiSelect")
                .or_else(|| q.get("multi_select"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let options = q
                .get("options")
                .and_then(Value::as_array)
                .map(|opts| {
                    opts.iter()
                        .filter_map(|o| {
                            let label = o.get("label").and_then(Value::as_str)?.to_owned();
                            let description = o
                                .get("description")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned();
                            Some(QuestionOptionView { label, description })
                        })
                        .collect()
                })
                .unwrap_or_default();
            Some(QuestionView {
                header,
                question,
                multi_select,
                options,
            })
        })
        .collect()
}

fn turn_note(t: &nc_protocol::Turn) -> Option<String> {
    let cause = match t.cause.as_deref() {
        Some("server_restart") => Some("Cut short when the server restarted."),
        Some("server_shutdown") => Some("Cut short when the server stopped."),
        Some("provider_exited") => Some("The agent stopped unexpectedly."),
        Some("interrupt_unanswered") => Some("Stopped: the agent didn't respond to the interrupt."),
        _ => None,
    };
    match (t.status, cause, &t.error) {
        (TurnStatus::Completed | TurnStatus::Running, _, _) => None,
        (_, Some(c), _) => Some(c.to_owned()),
        (TurnStatus::Failed, None, Some(e)) => Some(match classify_turn_error(t) {
            TurnErrorKind::AuthExpired => {
                format!("Sign-in expired — re-authenticate in Settings. ({e})")
            }
            TurnErrorKind::RateLimited => {
                format!("Rate limited by provider — wait a moment and retry. ({e})")
            }
            TurnErrorKind::Overloaded => {
                format!("Provider is overloaded — retry shortly. ({e})")
            }
            TurnErrorKind::None | TurnErrorKind::Other => e.clone(),
        }),
        (TurnStatus::Interrupted, None, _) => Some("Interrupted.".to_owned()),
        (TurnStatus::Failed, None, None) => Some("Failed.".to_owned()),
    }
}

fn pretty(v: &Value) -> String {
    serde_json::to_string_pretty(v).unwrap_or_default()
}

fn parse_secret_prompt(tool_name: &str, input: &Value) -> Option<SecretPromptView> {
    if tool_name != "RequestSecret" {
        return None;
    }
    let name = input.get("name").and_then(Value::as_str)?.trim().to_owned();
    let prompt = input
        .get("prompt")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if name.is_empty() {
        return None;
    }
    Some(SecretPromptView { name, prompt })
}

const SLASH_CATALOG: &[(&str, &str, &str)] = &[
    ("/plan", "/plan", "Switch thread to read-only plan mode"),
    (
        "/default",
        "/default",
        "Switch thread to default approval mode",
    ),
    (
        "/accept-edits",
        "/accept-edits",
        "Auto-accept file edits on this thread",
    ),
    (
        "/auto",
        "/auto",
        "Switch thread to native Auto safety-reviewed mode",
    ),
    ("/title", "/title <name>", "Rename this thread"),
    ("/pin", "/pin", "Pin this thread to the top of the sidebar"),
    ("/unpin", "/unpin", "Unpin this thread"),
    ("/archive", "/archive", "Archive this thread"),
    (
        "/terminal",
        "/terminal",
        "Open an interactive terminal in this thread's directory",
    ),
    ("/stop", "/stop", "Interrupt the running turn"),
];

/// Built-in `/` slash commands whose name starts with `prefix` (case-insensitive).
pub fn slash_commands(prefix: &str) -> Vec<SlashCommandView> {
    let needle = prefix.trim().to_lowercase();
    SLASH_CATALOG
        .iter()
        .filter(|(name, _, _)| needle.is_empty() || name.starts_with(&needle))
        .map(|(name, usage, description)| SlashCommandView {
            name: (*name).into(),
            usage: (*usage).into(),
            description: (*description).into(),
        })
        .collect()
}

/// Parse a composer input line if it is a recognized `/` slash command.
pub fn parse_slash_command(input: &str) -> Option<SlashAction> {
    let trimmed = input.trim();
    if !trimmed.starts_with('/') {
        return None;
    }
    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let cmd = parts.next()?.to_lowercase();
    let arg = parts.next().map(str::trim).unwrap_or("");
    match cmd.as_str() {
        "/plan" if arg.is_empty() => Some(SlashAction::SetMode {
            mode: "plan".into(),
        }),
        "/default" if arg.is_empty() => Some(SlashAction::SetMode {
            mode: "default".into(),
        }),
        "/accept-edits" if arg.is_empty() => Some(SlashAction::SetMode {
            mode: "acceptEdits".into(),
        }),
        "/auto" if arg.is_empty() => Some(SlashAction::SetMode {
            mode: "auto".into(),
        }),
        "/title" if !arg.is_empty() => Some(SlashAction::Rename {
            title: arg.to_owned(),
        }),
        "/pin" if arg.is_empty() => Some(SlashAction::Pin { pinned: true }),
        "/unpin" if arg.is_empty() => Some(SlashAction::Pin { pinned: false }),
        "/archive" if arg.is_empty() => Some(SlashAction::Archive),
        "/terminal" if arg.is_empty() => Some(SlashAction::OpenTerminal),
        "/stop" if arg.is_empty() => Some(SlashAction::Interrupt),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvidenceLevel {
    Ok,
    Attention,
    Failing,
    Unknown,
}

impl EvidenceLevel {
    pub fn parse(s: &str) -> Self {
        match s {
            "ok" => Self::Ok,
            "attention" => Self::Attention,
            "failing" => Self::Failing,
            _ => Self::Unknown,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Attention => "attention",
            Self::Failing => "failing",
            Self::Unknown => "unknown",
        }
    }
}

/// The five distinct states from `provable.change.v2` (never collapse `not_seen` and `unread`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvidenceState {
    Done,
    Waiting,
    Held,
    NotSeen,
    Unread,
    Unknown,
}

impl EvidenceState {
    pub fn parse(s: &str) -> Self {
        match s {
            "done" => Self::Done,
            "waiting" => Self::Waiting,
            "held" => Self::Held,
            "not_seen" => Self::NotSeen,
            "unread" => Self::Unread,
            _ => Self::Unknown,
        }
    }

    pub fn label(self, raw: &str) -> String {
        match self {
            Self::Done => "done".into(),
            Self::Waiting => "waiting".into(),
            Self::Held => "held".into(),
            Self::NotSeen => "not seen".into(),
            Self::Unread => "unread".into(),
            Self::Unknown if raw.is_empty() => "unknown".into(),
            Self::Unknown => raw.to_owned(),
        }
    }
}

/// Semantic tone for Evidence badges (keeps formatting logic in shared Rust while native
/// SwiftUI and Iced views map tones to platform colors and accessibility traits).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvidenceTone {
    Neutral,
    Good,
    Info,
    Warning,
    Danger,
    Held,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvidenceBadge {
    pub label: String,
    pub tone: EvidenceTone,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvidenceFact {
    pub label: String,
    pub value: String,
}

/// One typed Evidence item (deployment, target/take summary, change stage/part, or judgement
/// requirement). Preserves `said` verbatim without parsing, dedicated `at` timestamps, and all
/// five distinct [`EvidenceState`] values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvidenceEntry {
    pub title: String,
    pub subtitle: Option<String>,
    pub said: Option<String>,
    pub at: Option<String>,
    pub state: Option<EvidenceState>,
    pub state_label: Option<String>,
    pub badges: Vec<EvidenceBadge>,
    pub facts: Vec<EvidenceFact>,
    pub children: Vec<EvidenceEntry>,
}

/// One repository row in a host's Evidence overview, carrying its on-demand action parameters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvidenceRepoAction {
    pub folder: String,
    pub name: String,
    pub level: EvidenceLevel,
    pub summary: String,
    pub updated_at: String,
    pub default_target: String,
    pub details: Vec<EvidenceEntry>,
}

/// Single-host Evidence overview panel (`provable.status.v4`, zero network).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvidenceOverviewPanel {
    pub host_id: String,
    pub host_name: String,
    pub schema: String,
    pub at: String,
    pub level: EvidenceLevel,
    pub held: Vec<String>,
    pub waiting: Vec<String>,
    pub reasons: Vec<String>,
    pub deployments: Vec<EvidenceEntry>,
    pub repositories: Vec<EvidenceRepoAction>,
}

/// On-demand Evidence detail panel shared by `show change` (`provable.change.v2`) and
/// `show evidence` (`provable.evidence.v1`, rendered as "Judgement & Evidence Chain").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvidenceSectionPanel {
    pub host_id: String,
    pub kind: String,
    pub title: String,
    pub schema: String,
    pub subtitle: String,
    pub summary: Option<String>,
    pub state: Option<EvidenceState>,
    pub state_label: Option<String>,
    pub badges: Vec<EvidenceBadge>,
    pub alerts: Vec<String>,
    pub facts: Vec<EvidenceFact>,
    pub entries: Vec<EvidenceEntry>,
}

fn short_sha(sha: &str) -> String {
    sha.chars().take(12).collect()
}

fn short_key(key: &str) -> String {
    const MAX: usize = 40;
    if key.chars().count() <= MAX {
        key.to_owned()
    } else {
        let prefix: String = key.chars().take(MAX).collect();
        format!("{prefix}…")
    }
}

fn level_tone(level: EvidenceLevel) -> EvidenceTone {
    match level {
        EvidenceLevel::Ok => EvidenceTone::Good,
        EvidenceLevel::Attention => EvidenceTone::Warning,
        EvidenceLevel::Failing => EvidenceTone::Danger,
        EvidenceLevel::Unknown => EvidenceTone::Neutral,
    }
}

pub fn evidence_overview_panel(
    host_id: &str,
    host_name: &str,
    raw: nc_protocol::wire::ops::EvidenceOverview,
) -> EvidenceOverviewPanel {
    let deployments = raw
        .deploying
        .into_iter()
        .map(|d| {
            let mut badges = vec![EvidenceBadge {
                label: if d.in_place { "in place" } else { "pending" }.into(),
                tone: if d.in_place {
                    EvidenceTone::Good
                } else {
                    EvidenceTone::Warning
                },
            }];
            if let Some(why) = &d.waiting_why {
                badges.push(EvidenceBadge {
                    label: format!("waiting: {why}"),
                    tone: EvidenceTone::Warning,
                });
            }
            EvidenceEntry {
                title: d.name,
                subtitle: Some(format!("{} @ {}", d.target, short_sha(&d.commit))),
                said: None,
                at: d.waiting_since,
                state: None,
                state_label: None,
                badges,
                facts: vec![],
                children: vec![],
            }
        })
        .collect();

    let repositories = raw
        .repositories
        .into_iter()
        .map(|r| {
            let default_target = r
                .targets
                .first()
                .map(|t| t.target.clone())
                .unwrap_or_else(|| "main".into());
            let mut summary = format!(
                "{} ok / {} attn / {} fail",
                r.checks_ok, r.checks_attention, r.checks_failing
            );
            if r.running_count > 0 {
                summary.push_str(&format!(" · {} running", r.running_count));
            }
            let mut details = Vec::new();
            for t in r.targets {
                let lvl = EvidenceLevel::parse(&t.level);
                let behind = if t.behind.is_empty() {
                    None
                } else {
                    Some(format!("behind: {}", t.behind.join(", ")))
                };
                details.push(EvidenceEntry {
                    title: format!("target {}", t.target),
                    subtitle: Some(format!("@ {}", short_sha(&t.commit))),
                    said: behind,
                    at: (!t.at.is_empty()).then_some(t.at),
                    state: None,
                    state_label: None,
                    badges: vec![EvidenceBadge {
                        label: lvl.label().into(),
                        tone: level_tone(lvl),
                    }],
                    facts: vec![],
                    children: vec![],
                });
            }
            for take in r.takes {
                let lvl = EvidenceLevel::parse(&take.level);
                details.push(EvidenceEntry {
                    title: format!("take {}", take.input),
                    subtitle: Some(format!("@ {}", short_sha(&take.commit))),
                    said: (!take.said.is_empty()).then_some(take.said),
                    at: (!take.at.is_empty()).then_some(take.at),
                    state: None,
                    state_label: None,
                    badges: vec![EvidenceBadge {
                        label: lvl.label().into(),
                        tone: level_tone(lvl),
                    }],
                    facts: vec![],
                    children: vec![],
                });
            }
            EvidenceRepoAction {
                folder: r.folder,
                name: r.name,
                level: EvidenceLevel::parse(&r.level),
                summary,
                updated_at: r.updated_at,
                default_target,
                details,
            }
        })
        .collect();

    EvidenceOverviewPanel {
        host_id: host_id.to_owned(),
        host_name: host_name.to_owned(),
        schema: raw.schema,
        at: raw.at,
        level: EvidenceLevel::parse(&raw.level),
        held: raw.held,
        waiting: raw.waiting,
        reasons: raw
            .reasons
            .into_iter()
            .map(|r| format!("[{}] {}", r.kind, r.text))
            .collect(),
        deployments,
        repositories,
    }
}

pub fn change_detail_panel(
    host_id: &str,
    raw: nc_protocol::wire::ops::ChangeDetail,
) -> EvidenceSectionPanel {
    let stands = EvidenceState::parse(&raw.stands);
    let stands_label = stands.label(&raw.stands);
    let entries = raw
        .stages
        .into_iter()
        .map(|s| {
            let state = EvidenceState::parse(&s.state);
            let state_label = state.label(&s.state);
            let children = s
                .parts
                .into_iter()
                .map(|p| {
                    let ps = EvidenceState::parse(&p.state);
                    let ps_label = ps.label(&p.state);
                    EvidenceEntry {
                        title: p.who,
                        subtitle: None,
                        said: (!p.said.is_empty()).then_some(p.said),
                        at: p.at,
                        state: Some(ps),
                        state_label: Some(ps_label),
                        badges: vec![],
                        facts: vec![],
                        children: vec![],
                    }
                })
                .collect();
            EvidenceEntry {
                title: s.stage,
                subtitle: None,
                said: (!s.said.is_empty()).then_some(s.said),
                at: None,
                state: Some(state),
                state_label: Some(state_label),
                badges: vec![],
                facts: vec![],
                children,
            }
        })
        .collect();

    EvidenceSectionPanel {
        host_id: host_id.to_owned(),
        kind: "change".into(),
        title: "Change Progress".into(),
        schema: raw.schema,
        subtitle: format!("{} @ {}", raw.target, short_sha(&raw.commit)),
        summary: (!raw.subject.is_empty()).then_some(raw.subject),
        state: Some(stands),
        state_label: Some(stands_label),
        badges: vec![],
        alerts: vec![],
        facts: vec![EvidenceFact {
            label: "folder".into(),
            value: raw.folder,
        }],
        entries,
    }
}

pub fn evidence_detail_panel(
    host_id: &str,
    raw: nc_protocol::wire::ops::EvidenceDetail,
) -> EvidenceSectionPanel {
    let mut badges = vec![
        EvidenceBadge {
            label: if raw.complete {
                "complete"
            } else {
                "incomplete"
            }
            .into(),
            tone: if raw.complete {
                EvidenceTone::Good
            } else {
                EvidenceTone::Warning
            },
        },
        EvidenceBadge {
            label: if raw.admitted {
                "admitted"
            } else {
                "not admitted"
            }
            .into(),
            tone: if raw.admitted {
                EvidenceTone::Good
            } else {
                EvidenceTone::Danger
            },
        },
    ];
    if raw.require_confined {
        badges.push(EvidenceBadge {
            label: "require_confined".into(),
            tone: EvidenceTone::Info,
        });
    }

    let mut facts = Vec::new();
    if let Some(ch) = raw.channel {
        let keys = if ch.signed_by.is_empty() {
            "none".into()
        } else {
            ch.signed_by
                .iter()
                .map(|k| short_key(k))
                .collect::<Vec<_>>()
                .join(" · ")
        };
        facts.push(EvidenceFact {
            label: "Channel".into(),
            value: format!(
                "signed={} · names={} · at={} · signed_by: {}",
                if ch.signed { "yes" } else { "no" },
                ch.names
                    .as_deref()
                    .map(short_sha)
                    .unwrap_or_else(|| "—".into()),
                ch.at
                    .as_deref()
                    .map(short_sha)
                    .unwrap_or_else(|| "—".into()),
                keys
            ),
        });
    }

    let entries = raw
        .requirements
        .into_iter()
        .map(|r| {
            let mut req_badges = vec![EvidenceBadge {
                label: if r.met { "met" } else { "unmet" }.into(),
                tone: if r.met {
                    EvidenceTone::Good
                } else {
                    EvidenceTone::Danger
                },
            }];
            if let Some(conf) = &r.confined {
                let tone = match conf.as_str() {
                    "provable" => EvidenceTone::Good,
                    "inherited" => EvidenceTone::Info,
                    "none" => EvidenceTone::Warning,
                    _ => EvidenceTone::Neutral,
                };
                req_badges.push(EvidenceBadge {
                    label: format!("confined: {conf}"),
                    tone,
                });
            }
            let mut req_facts = Vec::new();
            if let Some(by) = &r.signed_by {
                req_facts.push(EvidenceFact {
                    label: "by".into(),
                    value: short_key(by),
                });
            }
            EvidenceEntry {
                title: r.name,
                subtitle: None,
                said: (!r.said.is_empty()).then_some(r.said),
                at: None,
                state: None,
                state_label: None,
                badges: req_badges,
                facts: req_facts,
                children: vec![],
            }
        })
        .collect();

    EvidenceSectionPanel {
        host_id: host_id.to_owned(),
        kind: "judgement".into(),
        title: "Judgement & Evidence Chain".into(),
        schema: raw.schema,
        subtitle: format!("{} @ {}", raw.target, short_sha(&raw.commit)),
        summary: None,
        state: None,
        state_label: None,
        badges,
        alerts: raw.gaps,
        facts,
        entries,
    }
}

/// Only the attempt reports publication. A finished run may still be waiting
/// for other machines or the gate.
pub(crate) fn admission_summary(task: &serde_json::Value) -> Option<String> {
    let rev: String = task["rev"].as_str()?.chars().take(8).collect();
    let result = &task["result"];
    let state = result["came"].as_str().or_else(|| task["state"].as_str())?;
    let mut parts = vec![format!(
        "{} · {rev} · {}",
        task["target"].as_str()?,
        state.replace('_', " ")
    )];
    for run in task["runs"].as_array().into_iter().flatten() {
        let label = match run["command"].as_str() {
            Some("build") => "Build",
            Some("admit" | "take") => "Checks",
            _ => "Run",
        };
        let mut summary = format!("{label} {}", run["state"].as_str()?.replace('_', " "));
        if let Some(steps) = run["steps"].as_array() {
            let failed = steps.iter().find(|s| s["state"] == "Failed");
            let pending = steps.iter().find(|s| s["state"].is_null());
            if let Some(step) = failed.or(pending)
                && let Some(name) = step["step"].as_str()
            {
                summary.push_str(&format!(" · {name}"));
                if failed.is_some() {
                    summary.push_str(" failed");
                }
            }
        }
        parts.push(summary);
    }
    for (key, label) in [("channel", "Published"), ("branch", "Landed")] {
        if let Some(value) = result[key].as_str() {
            parts.push(format!("{label} {value}"));
        }
    }
    if task["progress"] == "unavailable" || task["unread"] == true || result["unread"] == true {
        parts.push("Progress incomplete".into());
    }
    if let Some(schema) = task["schema"].as_str() {
        parts.push(format!("{schema} · upgrade required"));
    }
    Some(parts.join("  •  "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn account_choices_follow_host_and_deepest_domain_for_every_folder() {
        let account = |host: &str, domain: Option<&str>| AccountView {
            host_id: host.into(),
            domain_id: domain.map(str::to_owned),
            requires_import: false,
            provider: "codex".into(),
            id: host.into(),
            label: "test".into(),
            name: "test".into(),
            signed_in: true,
            email: None,
        };
        let domain = |id: &str, root: &str| DomainView {
            id: id.into(),
            host_id: "mac".into(),
            name: id.into(),
            roots: vec![root.into()],
            authorities: vec![],
        };
        let shell = ShellView {
            projects: vec![],
            threads: vec![],
            accounts: vec![
                account("mac", Some("oss")),
                account("mac", Some("oss")),
                account("linux", Some("oss")),
                account("mac", Some("private")),
                account("mac", None),
            ],
            domains: vec![domain("oss", "/src"), domain("private", "/src/internal")],
        };
        assert_eq!(
            shell
                .eligible_accounts("mac", "/src/repo", &["/src/lib".into()])
                .len(),
            2
        );
        assert_eq!(
            shell.eligible_accounts("mac", "/src/internal", &[]),
            vec![&shell.accounts[3]]
        );
        assert_eq!(
            shell.eligible_accounts("mac", "/src2", &[]),
            vec![&shell.accounts[4]]
        );
        for path in ["/src/internal", "/elsewhere", "relative", "/src/../src"] {
            assert!(
                shell
                    .eligible_accounts("mac", "/src", &[path.into()])
                    .is_empty()
            );
        }
    }

    #[test]
    fn admission_rows_preserve_failures_and_avoid_inferring_publication() {
        let row = admission_summary(&json!({
            "target":"main","rev":"1234567890","state":"running","unread":true,
            "runs":[{"command":"admit","state":"ended","steps":[
                {"step":"a","state":null},{"step":"tests","state":"Failed"}]},
                {"command":"build","state":"running","steps":[{"step":"server","state":null}]}]
        }))
        .unwrap();
        assert_eq!(
            row,
            "main · 12345678 · running  •  Checks ended · tests failed  •  Build running · server  •  Progress incomplete"
        );
    }

    #[test]
    fn evidence_detail_panel_preserves_confined_variants_and_shortens_keys() {
        let raw = ops::EvidenceDetail {
            schema: "provable.evidence.v1".into(),
            folder: "/repos/nix-code".into(),
            target: "main".into(),
            commit: "62f3073812949e8b0f888428ab877aef0cbbab3f".into(),
            complete: true,
            admitted: true,
            admission: Some("adm.json".into()),
            admission_commit: Some("62f3073812949e8b0f888428ab877aef0cbbab3f".into()),
            require_confined: false,
            gaps: vec![],
            channel: Some(ops::ChannelEvidence {
                at: Some("92a60d61f77d786dbd917b01052eb4ce701efd1b".into()),
                names: Some("62f3073812949e8b0f888428ab877aef0cbbab3f".into()),
                signed: true,
                signed_by: vec!["mldsa65 ".to_owned() + &"A".repeat(80)],
            }),
            requirements: vec![
                ops::RequirementRow {
                    name: "r1".into(),
                    met: true,
                    said: "ok".into(),
                    confined: Some("provable".into()),
                    signed_by: None,
                    run: Some("run1".into()),
                    newest_failed: Some(false),
                },
                ops::RequirementRow {
                    name: "r2".into(),
                    met: true,
                    said: "ok".into(),
                    confined: Some("inherited".into()),
                    signed_by: None,
                    run: None,
                    newest_failed: None,
                },
                ops::RequirementRow {
                    name: "r3".into(),
                    met: true,
                    said: "ok".into(),
                    confined: Some("none".into()),
                    signed_by: None,
                    run: None,
                    newest_failed: None,
                },
                ops::RequirementRow {
                    name: "r4".into(),
                    met: true,
                    said: "host check".into(),
                    confined: None,
                    signed_by: None,
                    run: None,
                    newest_failed: None,
                },
            ],
        };
        let p = evidence_detail_panel("h1", raw);
        assert_eq!(p.title, "Judgement & Evidence Chain");
        assert_eq!(p.subtitle, "main @ 62f307381294");
        assert!(!p.badges.iter().any(|b| b.label == "require_confined"));
        assert!(p.facts[0].value.contains('…'));
        let conf_badges: Vec<Option<(&str, EvidenceTone)>> = p
            .entries
            .iter()
            .map(|e| {
                e.badges
                    .iter()
                    .find(|b| b.label.starts_with("confined:"))
                    .map(|b| (b.label.as_str(), b.tone))
            })
            .collect();
        assert_eq!(
            conf_badges,
            vec![
                Some(("confined: provable", EvidenceTone::Good)),
                Some(("confined: inherited", EvidenceTone::Info)),
                Some(("confined: none", EvidenceTone::Warning)),
                None,
            ]
        );
    }

    #[test]
    fn tool_summaries() {
        assert_eq!(
            tool_summary("Bash", &json!({"command": "ls -la\necho"})),
            "ls -la"
        );
        assert_eq!(
            tool_summary("Write", &json!({"file_path": "/a/b.txt", "content": "x"})),
            "/a/b.txt"
        );
        assert_eq!(
            tool_summary("mcp__x__y", &json!({"n": 1, "q": "find"})),
            "find"
        );
        assert_eq!(
            tool_summary("Bash", &json!({"command": "x".repeat(200)}))
                .chars()
                .count(),
            121
        );
    }

    #[test]
    fn result_texts() {
        assert_eq!(result_text(&json!("ok")), "ok");
        assert_eq!(
            result_text(&json!([{"type": "text", "text": "a"}, {"type": "text", "text": "b"}])),
            "a\nb"
        );
    }

    #[test]
    fn tilde_shortening() {
        assert_eq!(tilde("/Users/ncohen", "/Users/ncohen"), "~");
        assert_eq!(tilde("/Users/ncohen/src", "/Users/ncohen"), "~/src");
        assert_eq!(tilde("/Users/ncohen2", "/Users/ncohen"), "/Users/ncohen2");
        assert_eq!(tilde("/tmp", "/Users/ncohen"), "/tmp");
    }

    #[test]
    fn parses_ask_user_question_and_classifies_errors() {
        let qs = parse_questions(
            "AskUserQuestion",
            &json!({
                "questions": [{
                    "header": "Database",
                    "question": "Which DB?",
                    "multiSelect": false,
                    "options": [
                        { "label": "SQLite", "description": "Embedded" },
                        { "label": "Postgres", "description": "Server" }
                    ]
                }]
            }),
        );
        assert_eq!(qs.len(), 1);
        assert_eq!(qs[0].header, "Database");
        assert_eq!(qs[0].options.len(), 2);
        assert!(parse_questions("Bash", &json!({"command": "ls"})).is_empty());

        let mk_turn = |err: &str| nc_protocol::Turn {
            id: "u".into(),
            ordinal: 1,
            status: TurnStatus::Failed,
            continues: None,
            origin: None,
            sender: None,
            cause: None,
            error: Some(err.into()),
            cost_usd: None,
            started_at: 0,
            ended_at: Some(1),
            checkpoint: None,
            rolled_back: false,
        };
        assert_eq!(
            classify_turn_error(&mk_turn("HTTP 401 unauthorized: token expired")),
            TurnErrorKind::AuthExpired
        );
        assert_eq!(
            classify_turn_error(&mk_turn("429 rate_limit exceeded")),
            TurnErrorKind::RateLimited
        );
        assert_eq!(
            classify_turn_error(&mk_turn("529 overloaded_error")),
            TurnErrorKind::Overloaded
        );
        assert_eq!(
            classify_turn_error(&mk_turn("unexpected exit")),
            TurnErrorKind::Other
        );
    }

    #[test]
    fn parses_secret_prompt_and_slash_commands() {
        let sp = parse_secret_prompt(
            "RequestSecret",
            &json!({ "name": "API_TOKEN", "prompt": "Enter API token" }),
        )
        .unwrap();
        assert_eq!(sp.name, "API_TOKEN");
        assert_eq!(sp.prompt, "Enter API token");
        assert!(parse_secret_prompt("Bash", &json!({ "name": "x" })).is_none());

        assert_eq!(
            parse_slash_command("/plan"),
            Some(SlashAction::SetMode {
                mode: "plan".into()
            })
        );
        assert_eq!(
            parse_slash_command("/auto"),
            Some(SlashAction::SetMode {
                mode: "auto".into()
            })
        );
        assert_eq!(
            tool_summary("AutoReview", &json!({ "summary": "denied (risk: high)" })),
            "denied (risk: high)"
        );
        assert_eq!(
            tool_summary(
                "PermissionMode",
                &json!({ "summary": "auto unavailable → default" })
            ),
            "auto unavailable → default"
        );
        assert_eq!(
            parse_slash_command("/title  Fix PTY scrollback "),
            Some(SlashAction::Rename {
                title: "Fix PTY scrollback".into()
            })
        );
        assert_eq!(
            parse_slash_command("/terminal"),
            Some(SlashAction::OpenTerminal)
        );
        assert_eq!(parse_slash_command("/title"), None);
        assert_eq!(parse_slash_command("hello /plan"), None);
        assert!(!slash_commands("/p").is_empty());
        assert!(
            slash_commands("/p")
                .iter()
                .all(|c| c.name.starts_with("/p"))
        );
    }

    #[test]
    fn item_view_formats_agent_sender_label_and_leaves_human_none() {
        let base = |sender| nc_protocol::Item {
            id: "i1".into(),
            turn_id: "u1".into(),
            ordinal: 1,
            kind: ItemKind::UserText,
            status: ItemStatus::Done,
            text: "hi".into(),
            tool: None,
            result: None,
            is_error: false,
            sender,
        };
        assert_eq!(item_view(&base(None), None).sender_label, None);
        assert_eq!(
            item_view(&base(Some(nc_protocol::Sender::User)), None).sender_label,
            None
        );
        assert_eq!(
            item_view(
                &base(Some(nc_protocol::Sender::Agent {
                    thread_id: "t-coord".into(),
                    title: "Coordinator".into(),
                })),
                None,
            )
            .sender_label
            .as_deref(),
            Some("Agent: Coordinator")
        );
        assert_eq!(
            item_view(
                &base(Some(nc_protocol::Sender::Agent {
                    thread_id: "t-coord".into(),
                    title: String::new(),
                })),
                None,
            )
            .sender_label
            .as_deref(),
            Some("Agent: t-coord")
        );
    }
}
