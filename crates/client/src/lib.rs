//! nix3code's client core, shared by every app: it enrolls the device, keeps one signed
//! WebSocket to the server (reconnecting as needed), holds the shell and open threads, folds
//! events and streamed text into them, and tells the app when a view changed. Apps render
//! what [`Client::shell`] and [`Client::thread`] return and call the command methods.

pub mod config_file;
mod conn;
pub mod diff;
pub mod external;
pub mod hub;
pub mod markdown;
pub mod term;
pub mod view;

pub use hub::{Hub, HubChange, PendingEnrollment};

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64_STD;

use nc_protocol::wire::{ErrorCode, ops};
use nc_protocol::{Delta, Event, ItemStatus, Shell, Stored, ThreadDetail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc};

/// The device's private key, held by the platform (the Secure Enclave on Apple).
pub trait DeviceKey: Send + Sync {
    /// SEC1 compressed P-256 point.
    fn public_key(&self) -> Vec<u8>;
    /// ECDSA-P256-SHA256 over `message`, DER.
    fn sign(&self, message: &[u8]) -> Vec<u8>;
}

#[derive(Debug, Clone, PartialEq)]
pub enum Error {
    NotEnrolled,
    /// Couldn't reach the server, or the connection dropped.
    Connect(String),
    /// The server refused the connection (not the owner, revoked, …).
    Refused(String),
    /// The server refused a command.
    Server {
        code: ErrorCode,
        message: String,
    },
    Expired,
    Io(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::NotEnrolled => f.write_str("this device isn't enrolled"),
            Error::Connect(e) => write!(f, "can't reach the server: {e}"),
            Error::Refused(e) => write!(f, "the server refused this device: {e}"),
            Error::Server { code, message } => write!(f, "{code:?}: {message}"),
            Error::Expired => f.write_str("the enrollment expired; start again"),
            Error::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for Error {}

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Connection {
    Offline,
    Connecting,
    Online,
    /// The server refused this device; it won't connect until enrolled again.
    Refused,
}

/// Something the app should re-read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    Connection,
    Shell,
    Thread(String),
    Terminal(String),
}

/// What the device remembers between launches (next to the key, in the app's data directory).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Saved {
    server: Option<String>,
    token: Option<String>,
}

/// Maximum raw PTY scrollback retained locally per open terminal.
const MAX_TERMINAL_SCROLLBACK: usize = 64 * 1024;

#[derive(Default)]
struct State {
    connection: Option<Connection>,
    refusal: Option<String>,
    shell: Option<Shell>,
    threads: HashMap<String, Open>,
    terminals: HashMap<String, OpenTerminal>,
}

/// An open thread: the last snapshot plus folded events, text streamed ahead of the log, and
/// cached rendered [`crate::view::ItemView`]s for finalized items.
struct Open {
    admissions: Vec<String>,
    detail: Option<ThreadDetail>,
    live: HashMap<String, String>,
    view_cache: crate::view::ItemViewCache,
}

/// A subscribed interactive terminal: its metadata, output offset, and bounded raw scrollback.
struct OpenTerminal {
    info: ops::TerminalInfo,
    offset: u64,
    bytes: VecDeque<u8>,
}

impl OpenTerminal {
    fn from_opened(opened: ops::TerminalOpened) -> Self {
        let mut bytes = VecDeque::new();
        if let Ok(raw) = B64_STD.decode(&opened.data_b64) {
            push_ring(&mut bytes, &raw);
        }
        OpenTerminal {
            info: opened.info,
            offset: opened.offset,
            bytes,
        }
    }

    fn apply_snapshot(&mut self, opened: ops::TerminalOpened) {
        self.info = opened.info;
        let raw = B64_STD.decode(&opened.data_b64).unwrap_or_default();
        // Keep the server's snapshot authoritative if the stream jumped past what we had
        // locally, or simply replace with the server's tail up to `opened.offset`.
        if opened.offset >= self.offset {
            let start_of_snap = opened.offset.saturating_sub(raw.len() as u64);
            if start_of_snap <= self.offset {
                let skip = (self.offset - start_of_snap) as usize;
                push_ring(&mut self.bytes, &raw[skip.min(raw.len())..]);
            } else {
                self.bytes.clear();
                push_ring(&mut self.bytes, &raw);
            }
            self.offset = opened.offset;
        }
    }

    fn apply_output(&mut self, start_offset: u64, data: &[u8]) -> bool {
        let end_offset = start_offset.saturating_add(data.len() as u64);
        if end_offset <= self.offset {
            return false;
        }
        let slice = if start_offset < self.offset {
            let skip = (self.offset - start_offset) as usize;
            &data[skip.min(data.len())..]
        } else {
            data
        };
        push_ring(&mut self.bytes, slice);
        self.offset = end_offset;
        true
    }
}

fn push_ring(ring: &mut VecDeque<u8>, chunk: &[u8]) {
    if chunk.len() >= MAX_TERMINAL_SCROLLBACK {
        ring.clear();
        ring.extend(&chunk[chunk.len() - MAX_TERMINAL_SCROLLBACK..]);
    } else {
        let overflow = (ring.len() + chunk.len()).saturating_sub(MAX_TERMINAL_SCROLLBACK);
        if overflow > 0 {
            ring.drain(..overflow);
        }
        ring.extend(chunk);
    }
}

#[derive(Default)]
struct Dirty {
    connection: bool,
    shell: bool,
    threads: HashSet<String>,
    terminals: HashSet<String>,
}

#[derive(Clone)]
pub struct Client {
    inner: Arc<Inner>,
}

struct Inner {
    key: Arc<dyn DeviceKey>,
    file: PathBuf,
    saved: Mutex<Saved>,
    state: Mutex<State>,
    conn: Mutex<Option<conn::Handle>>,
    dirty: Mutex<Dirty>,
    admissions_changed: Notify,
    notify: Arc<Notify>,
    changes: Mutex<Option<mpsc::UnboundedReceiver<Change>>>,
    changes_tx: mpsc::UnboundedSender<Change>,
    supervisor: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

/// Views change at most this often; streamed text would otherwise redraw per token.
const COALESCE: Duration = Duration::from_millis(33);

impl Client {
    /// `state_dir` holds what the device remembers (server and token); the key stays with the
    /// platform. Must be called inside a tokio runtime.
    pub fn new(state_dir: PathBuf, key: Arc<dyn DeviceKey>) -> Client {
        let file = state_dir.join("client.json");
        let saved = std::fs::read(&file)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let (changes_tx, changes) = mpsc::unbounded_channel();
        let inner = Arc::new(Inner {
            key,
            file,
            saved: Mutex::new(saved),
            state: Mutex::default(),
            conn: Mutex::default(),
            dirty: Mutex::default(),
            admissions_changed: Notify::new(),
            notify: Arc::new(Notify::new()),
            changes: Mutex::new(Some(changes)),
            changes_tx,
            supervisor: Mutex::default(),
        });
        tokio::spawn(notifier(Arc::downgrade(&inner), inner.notify.clone()));
        Client { inner }
    }

    pub fn server(&self) -> Option<String> {
        self.inner.saved.lock().unwrap().server.clone()
    }

    pub fn enrolled(&self) -> bool {
        self.inner.saved.lock().unwrap().token.is_some()
    }

    /// The stream of changes; there is one, for the app's main loop.
    pub fn changes(&self) -> Option<mpsc::UnboundedReceiver<Change>> {
        self.inner.changes.lock().unwrap().take()
    }

    /// Start enrolling with the server at `server` (`host:port`). Show the returned code; the
    /// owner approves it on the server with `nix3code devices approve <code>`. Then call
    /// [`Enrollment::wait`].
    pub async fn enroll(&self, server: &str, label: &str) -> Result<Enrollment> {
        let handle = conn::connect(server, self.inner.key.clone(), None, None).await?;
        let started: ops::EnrollStarted = decode(
            handle
                .call("enroll.start", json!({ "label": label }))
                .await?,
        )?;
        Ok(Enrollment {
            client: self.clone(),
            server: server.to_owned(),
            handle,
            started,
        })
    }

    /// Keep a connection open from now on, reconnecting with backoff.
    pub fn start(&self) {
        let task = tokio::spawn(supervise(self.inner.clone()));
        if let Some(old) = self.inner.supervisor.lock().unwrap().replace(task) {
            old.abort();
        }
    }

    /// Disconnect for good (the host is being forgotten).
    pub fn stop(&self) {
        if let Some(task) = self.inner.supervisor.lock().unwrap().take() {
            task.abort();
        }
        self.inner.conn.lock().unwrap().take();
    }

    pub fn connection(&self) -> (Connection, Option<String>) {
        let s = self.inner.state.lock().unwrap();
        (
            s.connection.unwrap_or(Connection::Offline),
            s.refusal.clone(),
        )
    }

    pub fn shell(&self) -> Option<Shell> {
        self.inner.state.lock().unwrap().shell.clone()
    }

    /// The open thread as the app should draw it: streamed text is already in its items.
    pub fn thread(&self, id: &str) -> Option<ThreadDetail> {
        let s = self.inner.state.lock().unwrap();
        let open = s.threads.get(id)?;
        let mut d = open.detail.clone()?;
        for item in d
            .items
            .iter_mut()
            .filter(|i| i.status == ItemStatus::Streaming)
        {
            if let Some(live) = open.live.get(&item.id) {
                item.text.push_str(live);
            }
        }
        Some(d)
    }

    /// Build a [`crate::view::SharedThreadView`] directly from the folded thread state without
    /// cloning [`ThreadDetail`] or re-parsing finalized items' Markdown/tool JSON.
    pub fn thread_shared(
        &self,
        id: &str,
        host_id: &str,
        host_name: &str,
        catalog: Option<&ops::CatalogReply>,
    ) -> Option<crate::view::SharedThreadView> {
        let mut s = self.inner.state.lock().unwrap();
        let state = &mut *s;
        let shell = state.shell.as_ref();
        let open = state.threads.get_mut(id)?;
        let detail = open.detail.as_ref()?;
        let mut view = crate::view::thread_view_cached(
            detail,
            &open.live,
            &mut open.view_cache,
            shell,
            host_id,
            host_name,
            catalog,
        );
        view.admissions.clone_from(&open.admissions);
        Some(view)
    }

    /// Follow a thread: its snapshot now (if online) and its events from then on, also after
    /// reconnecting.
    pub async fn open_thread(&self, id: &str) -> Result<()> {
        self.inner
            .state
            .lock()
            .unwrap()
            .threads
            .entry(id.to_owned())
            .or_insert_with(|| Open {
                admissions: vec![],
                detail: None,
                live: HashMap::new(),
                view_cache: crate::view::ItemViewCache::default(),
            });
        let handle = self.inner.conn.lock().unwrap().clone();
        match handle {
            Some(h) => self.inner.subscribe_thread(&h, id).await,
            None => Ok(()),
        }
    }

    pub async fn close_thread(&self, id: &str) {
        self.inner.state.lock().unwrap().threads.remove(id);
        let handle = self.inner.conn.lock().unwrap().clone();
        if let Some(h) = handle {
            let _ = h
                .call("thread.unsubscribe", json!({ "thread_id": id }))
                .await;
        }
    }

    pub async fn add_project(&self, path: &str, name: &str) -> Result<String> {
        self.created("project.add", json!({ "path": path, "name": name }))
            .await
    }

    /// `config_dir` adopts an existing, signed-in Claude account directory on the server.
    pub async fn add_account(&self, label: &str, config_dir: Option<&str>) -> Result<String> {
        self.add_account_for("claude", label, config_dir).await
    }

    /// Add a login for `provider` (`"claude"`, `"antigravity"`, …). `config_dir` adopts an
    /// existing, signed-in account directory on the server.
    pub async fn add_account_for(
        &self,
        provider: &str,
        label: &str,
        config_dir: Option<&str>,
    ) -> Result<String> {
        self.created(
            "account.add",
            json!({ "provider": provider, "label": label, "config_dir": config_dir }),
        )
        .await
    }

    /// Put a login in an authorization domain, or (`None`) take it out of every one.
    pub async fn assign_account(&self, account_id: &str, domain_id: Option<&str>) -> Result<()> {
        self.call(
            "account.assign",
            json!({ "account_id": account_id, "domain_id": domain_id }),
        )
        .await
        .map(drop)
    }

    /// Add an authorization domain (`domain_id: None`) or replace one whole; returns its id.
    pub async fn set_domain(
        &self,
        domain_id: Option<&str>,
        name: &str,
        roots: &[String],
        authorities: &[nc_protocol::DomainAuthority],
    ) -> Result<String> {
        self.created(
            "domain.set",
            json!({ "domain_id": domain_id, "name": name, "roots": roots, "authorities": authorities }),
        )
        .await
    }

    /// Whether the server has each credential a domain's agents are given.
    pub async fn check_domain(&self, domain_id: &str) -> Result<ops::DomainChecked> {
        decode(
            self.call("domain.check", json!({ "domain_id": domain_id }))
                .await?,
        )
    }

    /// Start the provider's sign-in for a login; returns the page to open and optional device code.
    pub async fn login_start(&self, account_id: &str) -> Result<ops::LoginStarted> {
        decode(
            self.call("account.login.start", json!({ "account_id": account_id }))
                .await?,
        )
    }

    /// Hand the sign-in the code its page showed.
    pub async fn login_finish(&self, account_id: &str, code: &str) -> Result<ops::LoginState> {
        decode(
            self.call(
                "account.login.finish",
                json!({ "account_id": account_id, "code": code }),
            )
            .await?,
        )
    }

    pub async fn create_thread(
        &self,
        project_id: &str,
        account_id: &str,
        title: &str,
        model: &str,
    ) -> Result<String> {
        self.created("thread.create", json!({ "project_id": project_id, "account_id": account_id, "title": title, "model": model }))
            .await
    }

    /// Start a thread with its first message, in a directory on the server.
    #[allow(clippy::too_many_arguments)]
    pub async fn start_thread(
        &self,
        path: &str,
        add_dirs: &[String],
        account_id: &str,
        model: &str,
        text: &str,
        worktree: bool,
        permission_mode: Option<&str>,
    ) -> Result<ops::Started> {
        decode(
            self.call(
                "thread.start",
                json!({
                    "path": path,
                    "add_dirs": add_dirs,
                    "account_id": account_id,
                    "model": model,
                    "text": text,
                    "worktree": worktree,
                    "permission_mode": permission_mode,
                }),
            )
            .await?,
        )
    }

    pub async fn set_thread_mode(&self, thread_id: &str, permission_mode: &str) -> Result<()> {
        self.call(
            "thread.mode",
            json!({ "thread_id": thread_id, "permission_mode": permission_mode }),
        )
        .await
        .map(drop)
    }

    /// What a turn changed, with each file's patch.
    pub async fn turn_diff(&self, thread_id: &str, turn_id: &str) -> Result<ops::TurnDiff> {
        decode(
            self.call(
                "turn.diff",
                json!({ "thread_id": thread_id, "turn_id": turn_id }),
            )
            .await?,
        )
    }

    /// Restore the thread's working directory to a turn's checkpoint (`before` when `to_before`
    /// is true, `after` otherwise).
    pub async fn rollback_turn(
        &self,
        thread_id: &str,
        turn_id: &str,
        to_before: bool,
    ) -> Result<()> {
        self.call(
            "turn.rollback",
            json!({ "thread_id": thread_id, "turn_id": turn_id, "to_before": to_before }),
        )
        .await
        .map(drop)
    }

    pub async fn rename_thread(&self, thread_id: &str, title: &str) -> Result<()> {
        self.call(
            "thread.rename",
            json!({ "thread_id": thread_id, "title": title }),
        )
        .await
        .map(drop)
    }

    pub async fn pin_thread(&self, thread_id: &str, pinned: bool) -> Result<()> {
        self.call(
            "thread.pin",
            json!({ "thread_id": thread_id, "pinned": pinned }),
        )
        .await
        .map(drop)
    }

    pub async fn archive_thread(&self, thread_id: &str, archived: bool) -> Result<()> {
        self.call(
            "thread.archive",
            json!({ "thread_id": thread_id, "archived": archived }),
        )
        .await
        .map(drop)
    }

    pub async fn delete_thread(&self, thread_id: &str) -> Result<()> {
        self.call("thread.delete", json!({ "thread_id": thread_id }))
            .await
            .map(drop)?;
        self.inner.state.lock().unwrap().threads.remove(thread_id);
        Ok(())
    }

    /// The providers and models the server can run.
    pub async fn catalog(&self) -> Result<ops::CatalogReply> {
        decode(self.call("catalog", json!({})).await?)
    }

    /// The directories inside a directory on the server (`None`: its home directory).
    pub async fn list_dir(&self, path: Option<&str>) -> Result<ops::DirListing> {
        decode(self.call("fs.list", json!({ "path": path })).await?)
    }

    /// Search workspace files under `path` matching `query`.
    pub async fn search_files(
        &self,
        path: &str,
        query: &str,
        limit: Option<u32>,
    ) -> Result<ops::FileSearchReply> {
        decode(
            self.call(
                "fs.search",
                json!({ "path": path, "query": query, "limit": limit }),
            )
            .await?,
        )
    }

    /// Read a bounded line range of a file on the server.
    pub async fn read_file(
        &self,
        path: &str,
        start_line: Option<u32>,
        end_line: Option<u32>,
    ) -> Result<ops::FileReadReply> {
        decode(
            self.call(
                "fs.read",
                json!({ "path": path, "start_line": start_line, "end_line": end_line }),
            )
            .await?,
        )
    }

    /// Start a turn. Returns its id.
    pub async fn send(&self, thread_id: &str, text: &str) -> Result<String> {
        self.send_with_attachments(thread_id, text, &[]).await
    }

    /// Start a turn (or queue) with optional file/image attachments.
    pub async fn send_with_attachments(
        &self,
        thread_id: &str,
        text: &str,
        attachments: &[ops::Attachment],
    ) -> Result<String> {
        self.created(
            "thread.send",
            json!({ "thread_id": thread_id, "text": text, "attachments": attachments }),
        )
        .await
    }

    /// Interrupt a running turn (if any) and run `text` next.
    pub async fn steer(&self, thread_id: &str, text: &str) -> Result<String> {
        self.steer_with_attachments(thread_id, text, &[]).await
    }

    /// Steer with optional file/image attachments.
    pub async fn steer_with_attachments(
        &self,
        thread_id: &str,
        text: &str,
        attachments: &[ops::Attachment],
    ) -> Result<String> {
        self.created(
            "thread.steer",
            json!({ "thread_id": thread_id, "text": text, "attachments": attachments }),
        )
        .await
    }

    /// Explicitly override a Codex guardian denial recorded on `item_id`.
    pub async fn override_guardian_denial(&self, thread_id: &str, item_id: &str) -> Result<()> {
        self.call(
            "thread.override_guardian",
            json!({ "thread_id": thread_id, "item_id": item_id }),
        )
        .await
        .map(drop)
    }

    /// Edit a queued message's text.
    pub async fn edit_queued(&self, thread_id: &str, message_id: &str, text: &str) -> Result<()> {
        self.call(
            "thread.queue.edit",
            json!({ "thread_id": thread_id, "message_id": message_id, "text": text }),
        )
        .await
        .map(drop)
    }

    /// Move a queued message to 0-based `index`.
    pub async fn move_queued(&self, thread_id: &str, message_id: &str, index: u32) -> Result<()> {
        self.call(
            "thread.queue.move",
            json!({ "thread_id": thread_id, "message_id": message_id, "index": index }),
        )
        .await
        .map(drop)
    }

    /// Withdraw a message queued behind the running turn.
    pub async fn unqueue(&self, thread_id: &str, message_id: &str) -> Result<()> {
        self.call(
            "thread.unqueue",
            json!({ "thread_id": thread_id, "message_id": message_id }),
        )
        .await
        .map(drop)
    }

    pub async fn interrupt(&self, thread_id: &str) -> Result<()> {
        self.call("thread.interrupt", json!({ "thread_id": thread_id }))
            .await
            .map(drop)
    }

    pub async fn respond(&self, thread_id: &str, request_id: &str, allow: bool) -> Result<()> {
        self.respond_with(thread_id, request_id, allow, None, None, false)
            .await
    }

    pub async fn respond_with(
        &self,
        thread_id: &str,
        request_id: &str,
        allow: bool,
        updated_input: Option<Value>,
        message: Option<&str>,
        interrupt: bool,
    ) -> Result<()> {
        self.call(
            "request.respond",
            json!({
                "thread_id": thread_id,
                "request_id": request_id,
                "allow": allow,
                "updated_input": updated_input,
                "message": message,
                "interrupt": interrupt,
            }),
        )
        .await
        .map(drop)
    }

    /// Snapshot of a currently subscribed terminal (`info` + raw scrollback bytes).
    pub fn terminal(&self, terminal_id: &str) -> Option<(ops::TerminalInfo, Vec<u8>)> {
        let s = self.inner.state.lock().unwrap();
        let t = s.terminals.get(terminal_id)?;
        Some((t.info.clone(), t.bytes.iter().copied().collect()))
    }

    /// Open a new interactive PTY terminal in `thread_id`'s working directory or at `path`,
    /// subscribing this client to its live output stream.
    pub async fn open_terminal(
        &self,
        thread_id: Option<&str>,
        path: Option<&str>,
        cols: u16,
        rows: u16,
    ) -> Result<ops::TerminalOpened> {
        let opened: ops::TerminalOpened = decode(
            self.call(
                "terminal.open",
                json!({
                    "thread_id": thread_id,
                    "path": path,
                    "cols": cols,
                    "rows": rows,
                }),
            )
            .await?,
        )?;
        let id = opened.info.terminal_id.clone();
        self.inner
            .state
            .lock()
            .unwrap()
            .terminals
            .insert(id.clone(), OpenTerminal::from_opened(opened.clone()));
        self.inner.mark(|d| {
            d.terminals.insert(id);
        });
        Ok(opened)
    }

    /// List live terminals on the server, optionally filtered to one thread.
    pub async fn list_terminals(&self, thread_id: Option<&str>) -> Result<ops::TerminalListReply> {
        decode(
            self.call("terminal.list", json!({ "thread_id": thread_id }))
                .await?,
        )
    }

    /// Attach to an existing terminal and follow its output (including across reconnects).
    pub async fn subscribe_terminal(&self, terminal_id: &str) -> Result<ops::TerminalOpened> {
        let opened: ops::TerminalOpened = decode(
            self.call("terminal.subscribe", json!({ "terminal_id": terminal_id }))
                .await?,
        )?;
        let id = opened.info.terminal_id.clone();
        {
            let mut s = self.inner.state.lock().unwrap();
            match s.terminals.get_mut(&id) {
                Some(existing) => existing.apply_snapshot(opened.clone()),
                None => {
                    s.terminals
                        .insert(id.clone(), OpenTerminal::from_opened(opened.clone()));
                }
            }
        }
        self.inner.mark(|d| {
            d.terminals.insert(id);
        });
        Ok(opened)
    }

    /// Detach from a terminal's output stream without killing the shell on the server.
    pub async fn unsubscribe_terminal(&self, terminal_id: &str) {
        self.inner
            .state
            .lock()
            .unwrap()
            .terminals
            .remove(terminal_id);
        let handle = self.inner.conn.lock().unwrap().clone();
        if let Some(h) = handle {
            let _ = h
                .call(
                    "terminal.unsubscribe",
                    json!({ "terminal_id": terminal_id }),
                )
                .await;
        }
    }

    /// Send raw bytes to a terminal's PTY input.
    pub async fn terminal_input(&self, terminal_id: &str, bytes: &[u8]) -> Result<()> {
        self.call(
            "terminal.input",
            json!({
                "terminal_id": terminal_id,
                "data_b64": B64_STD.encode(bytes),
            }),
        )
        .await
        .map(drop)
    }

    /// Resize a terminal's PTY window.
    pub async fn terminal_resize(&self, terminal_id: &str, cols: u16, rows: u16) -> Result<()> {
        self.call(
            "terminal.resize",
            json!({
                "terminal_id": terminal_id,
                "cols": cols,
                "rows": rows,
            }),
        )
        .await?;
        if let Some(t) = self
            .inner
            .state
            .lock()
            .unwrap()
            .terminals
            .get_mut(terminal_id)
        {
            t.info.cols = cols;
            t.info.rows = rows;
        }
        Ok(())
    }

    /// Kill the terminal process on the server and remove it locally.
    pub async fn close_terminal(&self, terminal_id: &str) -> Result<()> {
        let res = self
            .call("terminal.close", json!({ "terminal_id": terminal_id }))
            .await
            .map(drop);
        self.inner
            .state
            .lock()
            .unwrap()
            .terminals
            .remove(terminal_id);
        res
    }

    /// Read this host's cached Provable status (`provable.status.v4`, zero network).
    pub async fn evidence_overview(&self) -> Result<ops::EvidenceOverview> {
        decode(self.call("evidence.overview", json!({})).await?)
    }

    /// Fetch on-demand change progress (`provable show change --json`, `provable.change.v2`).
    pub async fn evidence_change(
        &self,
        folder: &str,
        target: Option<&str>,
    ) -> Result<ops::ChangeDetail> {
        decode(
            self.call(
                "evidence.change",
                json!({ "folder": folder, "target": target }),
            )
            .await?,
        )
    }

    /// Fetch on-demand judgement & evidence chain (`provable show evidence --json`, `provable.evidence.v1`).
    pub async fn evidence_detail(&self, folder: &str, target: &str) -> Result<ops::EvidenceDetail> {
        decode(
            self.call(
                "evidence.detail",
                json!({ "folder": folder, "target": target }),
            )
            .await?,
        )
    }

    async fn created(&self, op: &str, body: Value) -> Result<String> {
        let c: ops::Created = decode(self.call(op, body).await?)?;
        Ok(c.id)
    }

    async fn call(&self, op: &str, body: Value) -> Result<Value> {
        let handle = self.inner.conn.lock().unwrap().clone();
        handle
            .ok_or_else(|| Error::Connect("offline".into()))?
            .call(op, body)
            .await
    }
}

fn decode<T: serde::de::DeserializeOwned>(v: Value) -> Result<T> {
    serde_json::from_value(v).map_err(|e| Error::Io(format!("unexpected reply: {e}")))
}

/// An enrollment waiting for the owner's approval.
pub struct Enrollment {
    client: Client,
    server: String,
    handle: conn::Handle,
    started: ops::EnrollStarted,
}

impl Enrollment {
    pub fn code(&self) -> &str {
        &self.started.code
    }

    /// Poll until approved, then remember the server and token. Fails if the code expires.
    pub async fn wait(self) -> Result<()> {
        loop {
            let status: ops::EnrollStatus = decode(
                self.handle
                    .call(
                        "enroll.poll",
                        json!({ "enrollment_id": self.started.enrollment_id }),
                    )
                    .await?,
            )?;
            match status {
                ops::EnrollStatus::Pending => tokio::time::sleep(Duration::from_secs(1)).await,
                ops::EnrollStatus::Expired => return Err(Error::Expired),
                ops::EnrollStatus::Approved { token } => {
                    let inner = &self.client.inner;
                    *inner.saved.lock().unwrap() = Saved {
                        server: Some(self.server.clone()),
                        token: Some(token),
                    };
                    inner.save()?;
                    inner.state.lock().unwrap().refusal = None;
                    return Ok(());
                }
            }
        }
    }
}

/// Wake the notifier so it sees the client is gone and ends.
impl Drop for Inner {
    fn drop(&mut self) {
        self.notify.notify_one();
    }
}

impl Inner {
    fn save(&self) -> Result<()> {
        let saved = self.saved.lock().unwrap().clone();
        if let Some(dir) = self.file.parent() {
            std::fs::create_dir_all(dir).map_err(|e| Error::Io(e.to_string()))?;
        }
        let tmp = self.file.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&saved).expect("serializes"))
            .map_err(|e| Error::Io(e.to_string()))?;
        std::fs::rename(&tmp, &self.file).map_err(|e| Error::Io(e.to_string()))
    }

    fn mark(&self, f: impl FnOnce(&mut Dirty)) {
        f(&mut self.dirty.lock().unwrap());
        self.notify.notify_one();
    }

    fn set_connection(&self, c: Connection, refusal: Option<String>) {
        {
            let mut s = self.state.lock().unwrap();
            s.connection = Some(c);
            if refusal.is_some() || c == Connection::Online {
                s.refusal = refusal;
            }
        }
        self.mark(|d| d.connection = true);
    }

    /// A logged event: fold it into the shell and any open thread it belongs to.
    pub(crate) fn event(&self, stored: &Stored) {
        let mut s = self.state.lock().unwrap();
        let mut changed_shell = false;
        if let Some(shell) = &mut s.shell {
            let before = shell.seq;
            shell.apply(stored);
            changed_shell = shell.seq != before && !item_event(&stored.event);
        }
        let mut changed_thread = None;
        if let Some(id) = stored.event.thread_id()
            && let Some(open) = s.threads.get_mut(id)
            && let Some(d) = &mut open.detail
        {
            d.apply(stored);
            open.view_cache.apply_event(&stored.event);
            // Streamed text the log now has, or no longer needs.
            match &stored.event {
                Event::ItemTextAppended { item_id, text, .. } => {
                    if let Some(live) = open.live.get_mut(item_id) {
                        *live = live
                            .strip_prefix(text.as_str())
                            .map(str::to_owned)
                            .unwrap_or_default();
                    }
                }
                Event::ItemFinished { item_id, .. } => {
                    open.live.remove(item_id);
                }
                Event::TurnEnded { .. } => open.live.clear(),
                _ => {}
            }
            changed_thread = Some(id.to_owned());
        }
        drop(s);
        self.mark(|d| {
            d.shell |= changed_shell;
            if let Some(id) = changed_thread {
                d.threads.insert(id);
            }
        });
    }

    pub(crate) fn delta(&self, delta: Delta) {
        let mut s = self.state.lock().unwrap();
        let Some(open) = s.threads.get_mut(&delta.thread_id) else {
            return;
        };
        open.live
            .entry(delta.item_id)
            .or_default()
            .push_str(&delta.text);
        drop(s);
        self.mark(|d| {
            d.threads.insert(delta.thread_id);
        });
    }

    pub(crate) fn terminal_output(&self, terminal_id: String, start_offset: u64, data: &[u8]) {
        let mut s = self.state.lock().unwrap();
        let Some(open) = s.terminals.get_mut(&terminal_id) else {
            return;
        };
        if !open.apply_output(start_offset, data) {
            return;
        }
        drop(s);
        self.mark(|d| {
            d.terminals.insert(terminal_id);
        });
    }

    pub(crate) fn terminal_exit(
        &self,
        terminal_id: String,
        code: Option<i32>,
        signal: Option<i32>,
    ) {
        let mut s = self.state.lock().unwrap();
        let Some(open) = s.terminals.get_mut(&terminal_id) else {
            return;
        };
        open.info.status = ops::TerminalStatus::Exited { code, signal };
        drop(s);
        self.mark(|d| {
            d.terminals.insert(terminal_id);
        });
    }

    async fn subscribe_shell(&self, h: &conn::Handle) -> Result<()> {
        let shell: Shell = decode(h.call("shell.subscribe", json!({})).await?)?;
        self.state.lock().unwrap().shell = Some(shell);
        self.mark(|d| d.shell = true);
        Ok(())
    }

    // One refresh loop per connection. Reconnect and opening a thread both
    // trigger an immediate read. Closing the last thread stops polling.
    async fn follow_admissions(&self, h: &conn::Handle) {
        loop {
            let ids: Vec<_> = self.state.lock().unwrap().threads.keys().cloned().collect();
            if ids.is_empty() {
                self.admissions_changed.notified().await;
                continue;
            }
            let mut active = false;
            for id in ids {
                let rows: Vec<_> = match h.call("thread.admissions", json!({"thread_id":id})).await
                {
                    Ok(Value::Array(tasks)) => {
                        active |= tasks.iter().any(|t| t["result"].is_null());
                        tasks.iter().filter_map(view::admission_summary).collect()
                    }
                    _ => vec![],
                };
                let mut state = self.state.lock().unwrap();
                if let Some(open) = state.threads.get_mut(&id)
                    && open.admissions != rows
                {
                    open.admissions = rows;
                    drop(state);
                    self.mark(|d| {
                        d.threads.insert(id);
                    });
                }
            }
            let delay = Duration::from_secs(if active { 5 } else { 15 });
            let _ = tokio::time::timeout(delay, self.admissions_changed.notified()).await;
        }
    }

    async fn subscribe_thread(&self, h: &conn::Handle, id: &str) -> Result<()> {
        let detail: ThreadDetail = decode(
            h.call("thread.subscribe", json!({ "thread_id": id }))
                .await?,
        )?;
        let mut s = self.state.lock().unwrap();
        if let Some(open) = s.threads.get_mut(id) {
            open.admissions.clear();
            open.detail = Some(detail);
            open.live.clear();
            open.view_cache.clear();
        }
        drop(s);
        self.admissions_changed.notify_one();
        self.mark(|d| {
            d.threads.insert(id.to_owned());
        });
        Ok(())
    }

    /// After (re)connecting, or after the server asked for a resync.
    pub(crate) async fn resubscribe(&self, h: &conn::Handle) -> Result<()> {
        self.subscribe_shell(h).await?;
        let open: Vec<String> = self.state.lock().unwrap().threads.keys().cloned().collect();
        for id in open {
            self.subscribe_thread(h, &id).await?;
        }
        let open_terms: Vec<String> = self
            .state
            .lock()
            .unwrap()
            .terminals
            .keys()
            .cloned()
            .collect();
        for id in open_terms {
            match h
                .call("terminal.subscribe", json!({ "terminal_id": id }))
                .await
                .and_then(decode::<ops::TerminalOpened>)
            {
                Ok(snap) => {
                    if let Some(existing) = self.state.lock().unwrap().terminals.get_mut(&id) {
                        existing.apply_snapshot(snap);
                    }
                    self.mark(|d| {
                        d.terminals.insert(id);
                    });
                }
                Err(Error::Server {
                    code: ErrorCode::NotFound,
                    ..
                }) => {
                    // Server restarted or terminal was closed elsewhere; mark exited cleanly
                    // without breaking the connection resubscribe.
                    if let Some(existing) = self.state.lock().unwrap().terminals.get_mut(&id) {
                        existing.info.status = ops::TerminalStatus::Exited {
                            code: None,
                            signal: None,
                        };
                    }
                    self.mark(|d| {
                        d.terminals.insert(id);
                    });
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

fn item_event(e: &Event) -> bool {
    matches!(
        e,
        Event::ItemStarted { .. }
            | Event::ItemTextAppended { .. }
            | Event::ItemFinished { .. }
            | Event::ToolResultRecorded { .. }
    )
}

/// Coalesce changes: at most one per view per [`COALESCE`].
async fn notifier(inner: std::sync::Weak<Inner>, notify: Arc<Notify>) {
    loop {
        notify.notified().await;
        tokio::time::sleep(COALESCE).await;
        let Some(i) = inner.upgrade() else { return };
        let d = std::mem::take(&mut *i.dirty.lock().unwrap());
        let send = |c| {
            let _ = i.changes_tx.send(c);
        };
        if d.connection {
            send(Change::Connection);
        }
        if d.shell {
            send(Change::Shell);
        }
        for t in d.threads {
            send(Change::Thread(t));
        }
        for tid in d.terminals {
            send(Change::Terminal(tid));
        }
    }
}

/// Keep a connection to the saved server, with backoff; give up only when refused.
async fn supervise(inner: Arc<Inner>) {
    let mut backoff = Duration::from_millis(250);
    loop {
        let (server, token) = {
            let s = inner.saved.lock().unwrap();
            (s.server.clone(), s.token.clone())
        };
        let (Some(server), Some(token)) = (server, token) else {
            inner.set_connection(Connection::Offline, Some("not enrolled".into()));
            return;
        };
        inner.set_connection(Connection::Connecting, None);
        match conn::connect(
            &server,
            inner.key.clone(),
            Some(token),
            Some(Arc::downgrade(&inner)),
        )
        .await
        {
            Ok(handle) => {
                if inner.resubscribe(&handle).await.is_ok() {
                    *inner.conn.lock().unwrap() = Some(handle.clone());
                    inner.set_connection(Connection::Online, None);
                    backoff = Duration::from_millis(250);
                    tokio::select! {
                        _ = handle.closed() => {},
                        _ = inner.follow_admissions(&handle) => {},
                    }
                    *inner.conn.lock().unwrap() = None;
                }
                inner.set_connection(Connection::Offline, None);
            }
            Err(Error::Refused(why)) => {
                tracing::warn!(%why, "the server refused this device");
                inner.set_connection(Connection::Refused, Some(why));
                return;
            }
            Err(e) => {
                tracing::debug!(error = %e, "connect failed");
                inner.set_connection(Connection::Offline, None);
            }
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(10));
    }
}
