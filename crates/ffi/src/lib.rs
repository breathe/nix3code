//! The UniFFI surface of the client core, for Swift. Kept small and coarse: every change here
//! rewrites the generated header, and that recompiles every Swift file.
//!
//! - [`Core`]: one per app; enroll, start, read views, send commands.
//! - [`DeviceSigner`]: implemented in Swift over the Secure Enclave key.
//! - [`Changes`]: a pull stream (`await next()`) of which view to re-read.
//!
//! Views are plain records with presentation already decided here (tool summaries, result
//! text), so the Swift side only draws them.

use std::sync::{Arc, Mutex, OnceLock};

use nc_client::{Client, Connection, DeviceKey};
use nc_protocol::wire::ops;
use nc_protocol::{ItemKind, ItemStatus, RequestStatus, ThreadStatus, TurnStatus};
use serde_json::Value;

uniffi::setup_scaffolding!();

/// The core's own runtime: everything that does I/O or spawns runs here, whatever thread
/// Swift calls from.
fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("nix-code-core")
            .build()
            .expect("tokio runtime")
    })
}

async fn on_runtime<T: Send + 'static>(
    f: impl std::future::Future<Output = T> + Send + 'static,
) -> T {
    runtime().spawn(f).await.expect("core task panicked")
}

/// The device key, held by the platform.
#[uniffi::export(with_foreign)]
pub trait DeviceSigner: Send + Sync {
    /// SEC1 compressed P-256 public key (33 bytes).
    fn public_key(&self) -> Vec<u8>;
    /// ECDSA-P256-SHA256 over `message`, DER-encoded.
    fn sign(&self, message: Vec<u8>) -> Vec<u8>;
}

struct Signer(Arc<dyn DeviceSigner>);

impl DeviceKey for Signer {
    fn public_key(&self) -> Vec<u8> {
        self.0.public_key()
    }

    fn sign(&self, message: &[u8]) -> Vec<u8> {
        self.0.sign(message.to_vec())
    }
}

#[derive(Debug, uniffi::Error)]
pub enum CoreError {
    NotEnrolled,
    Offline { message: String },
    Refused { message: String },
    Server { code: String, message: String },
    Expired,
    Other { message: String },
}

impl std::fmt::Display for CoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CoreError::NotEnrolled => f.write_str("This device isn't enrolled."),
            CoreError::Offline { message } => write!(f, "Can't reach the server: {message}"),
            CoreError::Refused { message } => {
                write!(f, "The server refused this device: {message}")
            }
            CoreError::Server { message, .. } => f.write_str(message),
            CoreError::Expired => f.write_str("The enrollment code expired. Start again."),
            CoreError::Other { message } => f.write_str(message),
        }
    }
}

impl std::error::Error for CoreError {}

impl From<nc_client::Error> for CoreError {
    fn from(e: nc_client::Error) -> Self {
        use nc_client::Error as E;
        match e {
            E::NotEnrolled => CoreError::NotEnrolled,
            E::Connect(m) => CoreError::Offline { message: m },
            E::Refused(m) => CoreError::Refused { message: m },
            E::Server { code, message } => CoreError::Server {
                code: format!("{code:?}"),
                message,
            },
            E::Expired => CoreError::Expired,
            E::Io(m) => CoreError::Other { message: m },
        }
    }
}

type Result<T> = std::result::Result<T, CoreError>;

#[derive(uniffi::Object)]
pub struct Core {
    client: Client,
    /// The last catalog fetched, for naming models in views.
    catalog: Mutex<Option<ops::CatalogReply>>,
}

#[uniffi::export]
impl Core {
    /// `state_dir`: the app's data directory for the core (it keeps the server and token there).
    #[uniffi::constructor]
    pub fn new(state_dir: String, signer: Arc<dyn DeviceSigner>) -> Arc<Core> {
        let _rt = runtime().enter();
        Arc::new(Core {
            client: Client::new(state_dir.into(), Arc::new(Signer(signer))),
            catalog: Mutex::default(),
        })
    }

    pub fn enrolled(&self) -> bool {
        self.client.enrolled()
    }

    pub fn server(&self) -> Option<String> {
        self.client.server()
    }

    /// Start enrolling with `server` (`host:port`); show the code from the result.
    pub async fn enroll(&self, server: String, label: String) -> Result<Arc<PendingEnrollment>> {
        let c = self.client.clone();
        let e = on_runtime(async move { c.enroll(&server, &label).await }).await?;
        Ok(Arc::new(PendingEnrollment {
            code: e.code().to_owned(),
            enrollment: Mutex::new(Some(e)),
        }))
    }

    /// Keep a connection from now on.
    pub fn start(&self) {
        let _rt = runtime().enter();
        self.client.start();
    }

    /// The change stream; there is one, so call this once.
    pub fn changes(&self) -> Option<Arc<Changes>> {
        self.client.changes().map(|rx| {
            Arc::new(Changes {
                rx: tokio::sync::Mutex::new(rx),
            })
        })
    }

    pub fn connection(&self) -> ConnectionView {
        let (state, message) = self.client.connection();
        ConnectionView {
            state: match state {
                Connection::Offline => ConnectionState::Offline,
                Connection::Connecting => ConnectionState::Connecting,
                Connection::Online => ConnectionState::Online,
                Connection::Refused => ConnectionState::Refused,
            },
            message,
        }
    }

    pub fn shell(&self) -> Option<ShellView> {
        let catalog = self.catalog.lock().unwrap();
        self.client
            .shell()
            .map(|s| shell_view(&s, catalog.as_ref()))
    }

    pub fn thread(&self, id: String) -> Option<ThreadView> {
        let catalog = self.catalog.lock().unwrap();
        let shell = self.client.shell();
        self.client
            .thread(&id)
            .map(|d| thread_view(d, shell.as_ref(), catalog.as_ref()))
    }

    /// The providers and models the server can run. Fetch once connected.
    pub async fn catalog(&self) -> Result<CatalogView> {
        let c = self.client.clone();
        let reply = on_runtime(async move { c.catalog().await }).await?;
        let view = CatalogView {
            host: reply.host.clone(),
            providers: reply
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
                        })
                        .collect(),
                })
                .collect(),
        };
        *self.catalog.lock().unwrap() = Some(reply);
        Ok(view)
    }

    /// The directories inside a directory on the server (`None`: its home directory).
    pub async fn list_dir(&self, path: Option<String>) -> Result<DirListingView> {
        let c = self.client.clone();
        let l = on_runtime(async move { c.list_dir(path.as_deref()).await }).await?;
        Ok(DirListingView {
            display: tilde(&l.path, &l.home),
            path: l.path,
            parent: l.parent,
            home: l.home,
            dirs: l.dirs,
        })
    }

    /// Start a thread with its first message. Returns the thread's id.
    pub async fn start_thread(
        &self,
        path: String,
        add_dirs: Vec<String>,
        account_id: String,
        model: String,
        text: String,
    ) -> Result<String> {
        let c = self.client.clone();
        Ok(on_runtime(async move {
            c.start_thread(&path, &add_dirs, &account_id, &model, &text)
                .await
        })
        .await?
        .thread_id)
    }

    pub async fn open_thread(&self, id: String) -> Result<()> {
        let c = self.client.clone();
        Ok(on_runtime(async move { c.open_thread(&id).await }).await?)
    }

    pub async fn close_thread(&self, id: String) {
        let c = self.client.clone();
        on_runtime(async move { c.close_thread(&id).await }).await
    }

    pub async fn add_project(&self, path: String, name: String) -> Result<String> {
        let c = self.client.clone();
        Ok(on_runtime(async move { c.add_project(&path, &name).await }).await?)
    }

    pub async fn add_account(&self, label: String, config_dir: Option<String>) -> Result<String> {
        let c = self.client.clone();
        Ok(on_runtime(async move { c.add_account(&label, config_dir.as_deref()).await }).await?)
    }

    pub async fn create_thread(
        &self,
        project_id: String,
        account_id: String,
        title: String,
        model: String,
    ) -> Result<String> {
        let c = self.client.clone();
        Ok(on_runtime(async move {
            c.create_thread(&project_id, &account_id, &title, &model)
                .await
        })
        .await?)
    }

    pub async fn send(&self, thread_id: String, text: String) -> Result<String> {
        let c = self.client.clone();
        Ok(on_runtime(async move { c.send(&thread_id, &text).await }).await?)
    }

    pub async fn interrupt(&self, thread_id: String) -> Result<()> {
        let c = self.client.clone();
        Ok(on_runtime(async move { c.interrupt(&thread_id).await }).await?)
    }

    pub async fn respond(&self, thread_id: String, request_id: String, allow: bool) -> Result<()> {
        let c = self.client.clone();
        Ok(on_runtime(async move { c.respond(&thread_id, &request_id, allow).await }).await?)
    }
}

#[derive(uniffi::Object)]
pub struct PendingEnrollment {
    code: String,
    enrollment: Mutex<Option<nc_client::Enrollment>>,
}

#[uniffi::export]
impl PendingEnrollment {
    /// Show this; the owner runs `nix-code devices approve <code>` on the server.
    pub fn code(&self) -> String {
        self.code.clone()
    }

    /// Wait for approval (the device is then enrolled), or fail when the code expires.
    pub async fn wait(&self) -> Result<()> {
        let e = self
            .enrollment
            .lock()
            .unwrap()
            .take()
            .ok_or(CoreError::Other {
                message: "already waited".into(),
            })?;
        Ok(on_runtime(e.wait()).await?)
    }
}

#[derive(uniffi::Object)]
pub struct Changes {
    rx: tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<nc_client::Change>>,
}

#[uniffi::export]
impl Changes {
    /// The next view to re-read; `nil` once the core is gone.
    pub async fn next(&self) -> Option<Change> {
        self.rx.lock().await.recv().await.map(|c| match c {
            nc_client::Change::Connection => Change::Connection,
            nc_client::Change::Shell => Change::Shell,
            nc_client::Change::Thread(id) => Change::Thread { id },
        })
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Enum)]
pub enum Change {
    Connection,
    Shell,
    Thread { id: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum ConnectionState {
    Offline,
    Connecting,
    Online,
    Refused,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct ConnectionView {
    pub state: ConnectionState,
    pub message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct ShellView {
    pub projects: Vec<ProjectView>,
    pub accounts: Vec<AccountView>,
    /// Most recently active first.
    pub threads: Vec<ThreadRow>,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct ProjectView {
    pub id: String,
    pub name: String,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct AccountView {
    pub id: String,
    /// The provider kind, as in the catalog: "claude".
    pub provider: String,
    /// The login's name: "work".
    pub label: String,
    /// "Claude (work)".
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct CatalogView {
    /// The server's host name.
    pub host: String,
    pub providers: Vec<ProviderView>,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct ProviderView {
    pub kind: String,
    pub name: String,
    pub default_model: String,
    pub models: Vec<ModelView>,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct ModelView {
    pub id: String,
    pub name: String,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct DirListingView {
    pub path: String,
    /// The path with the home directory as `~`.
    pub display: String,
    pub parent: Option<String>,
    pub home: String,
    pub dirs: Vec<String>,
}

/// Where and with what a thread runs, in words.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct ThreadInfo {
    pub project_name: String,
    pub project_path: String,
    pub add_dirs: Vec<String>,
    pub account_id: String,
    /// "Claude (work)".
    pub account_name: String,
    pub model: String,
    /// "Haiku 5.5", or the model's id when the catalog doesn't know it.
    pub model_name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum ThreadState {
    Idle,
    Running,
    /// An approval is waiting.
    Waiting,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct ThreadRow {
    pub id: String,
    pub title: String,
    pub info: ThreadInfo,
    pub state: ThreadState,
    pub pending_requests: u32,
    /// Unix ms.
    pub updated_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum TurnState {
    Running,
    Completed,
    Interrupted,
    Failed,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct TurnView {
    pub id: String,
    pub ordinal: u32,
    pub state: TurnState,
    /// Started by the server to continue a turn a restart cut short.
    pub is_continuation: bool,
    /// What ended it, in words, when it didn't simply complete.
    pub note: Option<String>,
    /// Unix ms.
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub cost_usd: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum ItemKindView {
    User,
    Assistant,
    Thinking,
    Tool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum ItemState {
    Streaming,
    Done,
    Aborted,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum RequestState {
    Pending,
    Allowed,
    Denied,
    Expired,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct RequestView {
    pub id: String,
    pub item_id: Option<String>,
    pub tool_name: String,
    pub summary: String,
    pub input: String,
    pub state: RequestState,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct ThreadView {
    pub id: String,
    pub title: String,
    pub info: ThreadInfo,
    pub state: ThreadState,
    pub turns: Vec<TurnView>,
    pub items: Vec<ItemView>,
    pub requests: Vec<RequestView>,
}

fn thread_state(s: ThreadStatus) -> ThreadState {
    match s {
        ThreadStatus::Idle => ThreadState::Idle,
        ThreadStatus::Running => ThreadState::Running,
        ThreadStatus::Waiting => ThreadState::Waiting,
    }
}

fn tilde(path: &str, home: &str) -> String {
    match path.strip_prefix(home) {
        Some("") => "~".into(),
        Some(rest) if rest.starts_with('/') => format!("~{rest}"),
        _ => path.to_owned(),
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
        project_name: project.map(|p| p.name.clone()).unwrap_or_default(),
        project_path: project.map(|p| p.path.clone()).unwrap_or_default(),
        add_dirs: t.add_dirs.clone(),
        account_id: t.account_id.clone(),
        account_name: account
            .map(|a| account_name(a, catalog))
            .unwrap_or_default(),
        model: t.model.clone(),
        model_name,
    }
}

fn shell_view(s: &nc_protocol::Shell, catalog: Option<&ops::CatalogReply>) -> ShellView {
    ShellView {
        threads: s
            .threads
            .iter()
            .map(|t| ThreadRow {
                id: t.id.clone(),
                title: t.title.clone(),
                info: thread_info(t, Some(s), catalog),
                state: thread_state(t.status),
                pending_requests: t.pending_requests,
                updated_at: t.updated_at,
            })
            .collect(),
        projects: s
            .projects
            .iter()
            .map(|p| ProjectView {
                id: p.id.clone(),
                name: p.name.clone(),
                path: p.path.clone(),
            })
            .collect(),
        accounts: s
            .accounts
            .iter()
            .map(|a| AccountView {
                id: a.id.clone(),
                provider: a.provider.clone(),
                label: a.label.clone(),
                name: account_name(a, catalog),
            })
            .collect(),
    }
}

fn turn_note(t: &nc_protocol::Turn) -> Option<String> {
    let cause = match t.cause.as_deref() {
        Some("server_restart") => Some("Cut short when the server restarted."),
        Some("server_shutdown") => Some("Cut short when the server stopped."),
        Some("provider_exited") => Some("Claude stopped unexpectedly."),
        Some("interrupt_unanswered") => Some("Stopped: Claude didn't respond to the interrupt."),
        _ => None,
    };
    match (t.status, cause, &t.error) {
        (TurnStatus::Completed | TurnStatus::Running, _, _) => None,
        (_, Some(c), _) => Some(c.to_owned()),
        (TurnStatus::Failed, None, Some(e)) => Some(e.clone()),
        (TurnStatus::Interrupted, None, _) => Some("Interrupted.".to_owned()),
        (TurnStatus::Failed, None, None) => Some("Failed.".to_owned()),
    }
}

fn thread_view(
    d: nc_protocol::ThreadDetail,
    shell: Option<&nc_protocol::Shell>,
    catalog: Option<&ops::CatalogReply>,
) -> ThreadView {
    ThreadView {
        id: d.thread.id.clone(),
        title: d.thread.title.clone(),
        info: thread_info(&d.thread, shell, catalog),
        state: thread_state(d.thread.status),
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
                is_continuation: t.continues.is_some(),
                note: turn_note(t),
                started_at: t.started_at,
                ended_at: t.ended_at,
                cost_usd: t.cost_usd,
            })
            .collect(),
        items: d
            .items
            .iter()
            .map(|i| ItemView {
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
                text: i.text.clone(),
                blocks: if i.kind == ItemKind::AssistantText {
                    markdown(&i.text)
                } else {
                    vec![]
                },
                tool_name: i.tool.as_ref().map(|t| t.name.clone()),
                tool_summary: i.tool.as_ref().map(|t| tool_summary(&t.name, &t.input)),
                tool_input: i.tool.as_ref().map(|t| pretty(&t.input)),
                result: i.result.as_ref().map(result_text),
                is_error: i.is_error,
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
                state: match r.status {
                    RequestStatus::Pending => RequestState::Pending,
                    RequestStatus::Allowed => RequestState::Allowed,
                    RequestStatus::Denied => RequestState::Denied,
                    RequestStatus::Expired => RequestState::Expired,
                },
            })
            .collect(),
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Enum)]
pub enum MdKind {
    Paragraph,
    Heading { level: u8 },
    Code { language: Option<String> },
    ListItem { marker: String },
    Rule,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct MdBlock {
    pub kind: MdKind,
    /// List nesting.
    pub depth: u32,
    pub quoted: bool,
    pub spans: Vec<MdSpan>,
    /// A code block's text.
    pub code: String,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct MdSpan {
    pub text: String,
    pub bold: bool,
    pub italic: bool,
    pub code: bool,
    pub strike: bool,
    pub link: Option<String>,
}

fn markdown(text: &str) -> Vec<MdBlock> {
    use nc_client::markdown::{BlockKind, parse};
    parse(text)
        .into_iter()
        .map(|b| MdBlock {
            kind: match b.kind {
                BlockKind::Paragraph => MdKind::Paragraph,
                BlockKind::Heading { level } => MdKind::Heading { level },
                BlockKind::Code { language } => MdKind::Code { language },
                BlockKind::ListItem { marker } => MdKind::ListItem { marker },
                BlockKind::Rule => MdKind::Rule,
            },
            depth: b.depth,
            quoted: b.quoted,
            spans: b
                .spans
                .into_iter()
                .map(|s| MdSpan {
                    text: s.text,
                    bold: s.bold,
                    italic: s.italic,
                    code: s.code,
                    strike: s.strike,
                    link: s.link,
                })
                .collect(),
            code: b.code,
        })
        .collect()
}

fn pretty(v: &Value) -> String {
    serde_json::to_string_pretty(v).unwrap_or_default()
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

/// A tool result as text: Claude sends a string, or a list of content blocks.
fn result_text(v: &Value) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
}
