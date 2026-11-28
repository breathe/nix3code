//! One live `claude` process: a reader task that routes every line, and methods to drive it.
//!
//! The reader never waits on the owner. Control responses go to whoever is awaiting them,
//! control requests the adapter can answer alone (hooks, MCP) are answered at once, and
//! permission requests become events that the owner answers with [`Session::respond`].

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::Child;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::assemble::Assembler;
use crate::events::{Event, Outcome, PermissionRequest, TurnEnd};
use crate::wire::{self, ControlResponse, Incoming};

const CONTROL_TIMEOUT: Duration = Duration::from_secs(60);
const EXIT_GRACE: Duration = Duration::from_secs(10);
const STDERR_TAIL: usize = 50;

/// The process's pipes, or a fake's.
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

/// Sees every line in both directions, before parsing. The recorder uses it.
pub type Tap = Arc<dyn Fn(Dir, &str) + Send + Sync>;

#[derive(Debug)]
pub enum Error {
    Io(std::io::Error),
    /// The process is gone.
    Closed,
    Timeout,
    /// The CLI answered a control request with an error.
    Refused(String),
    /// No open permission request has this id (answered already, or withdrawn).
    UnknownRequest(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "claude I/O: {e}"),
            Error::Closed => f.write_str("claude process is gone"),
            Error::Timeout => f.write_str("claude did not answer in time"),
            Error::Refused(e) => write!(f, "claude refused: {e}"),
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

/// The owner's answer to a permission request.
#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    /// Run the tool, with its input as requested or replaced.
    Allow { updated_input: Option<Value> },
    /// Refuse; `message` reaches the model as the tool result. `interrupt` also ends the turn.
    Deny { message: String, interrupt: bool },
}

pub struct Session {
    inner: Arc<Inner>,
    reader: Mutex<Option<JoinHandle<()>>>,
}

struct Inner {
    stdin: tokio::sync::Mutex<Option<Box<dyn AsyncWrite + Send + Unpin>>>,
    pending: Mutex<HashMap<String, oneshot::Sender<ControlResponse>>>,
    permissions: Mutex<HashMap<String, PermissionRequest>>,
    next_id: AtomicU64,
    interrupting: AtomicBool,
    tap: Option<Tap>,
}

impl Session {
    /// Start the reader, send `initialize` and wait for its reply (which carries the CLI's
    /// commands, models and account; returned as is).
    pub async fn start(
        t: Transport,
        tap: Option<Tap>,
    ) -> Result<(Session, mpsc::UnboundedReceiver<Event>, Value)> {
        let inner = Arc::new(Inner {
            stdin: tokio::sync::Mutex::new(Some(t.stdin)),
            pending: Mutex::default(),
            permissions: Mutex::default(),
            next_id: AtomicU64::new(0),
            interrupting: AtomicBool::new(false),
            tap,
        });
        let tail = Arc::new(Mutex::new(VecDeque::new()));
        if let Some(stderr) = t.stderr {
            tokio::spawn(read_stderr(stderr, tail.clone(), inner.tap.clone()));
        }
        let (tx, rx) = mpsc::unbounded_channel();
        let reader = tokio::spawn(read_loop(inner.clone(), t.stdout, t.child, tail, tx));
        let session = Session {
            inner,
            reader: Mutex::new(Some(reader)),
        };
        let init = session
            .request(json!({ "subtype": "initialize", "hooks": {} }))
            .await?;
        Ok((session, rx, init))
    }

    /// Send a user message. Starts a turn when idle; the CLI queues it otherwise.
    pub async fn send(&self, text: &str) -> Result<()> {
        self.inner.write(&wire::user_text(text)).await
    }

    /// Stop the current turn. It ends with a [`TurnEnd`] whose outcome is `Interrupted`.
    pub async fn interrupt(&self) -> Result<()> {
        self.inner.interrupting.store(true, Ordering::SeqCst);
        self.request(json!({ "subtype": "interrupt" }))
            .await
            .map(drop)
    }

    pub async fn respond(&self, request_id: &str, decision: Decision) -> Result<()> {
        let req = self.inner.permissions.lock().unwrap().remove(request_id);
        let req = req.ok_or_else(|| Error::UnknownRequest(request_id.to_owned()))?;
        let body = match decision {
            Decision::Allow { updated_input } => json!({
                "behavior": "allow",
                "updatedInput": updated_input.unwrap_or(req.input),
                "toolUseID": req.tool_use_id,
            }),
            Decision::Deny { message, interrupt } => json!({
                "behavior": "deny",
                "message": message,
                "interrupt": interrupt,
                "toolUseID": req.tool_use_id,
            }),
        };
        self.inner
            .write(&wire::control_success(request_id, body))
            .await
    }

    pub async fn set_permission_mode(&self, mode: &str) -> Result<Value> {
        self.request(json!({ "subtype": "set_permission_mode", "mode": mode }))
            .await
    }

    pub async fn set_model(&self, model: &str) -> Result<Value> {
        self.request(json!({ "subtype": "set_model", "model": model }))
            .await
    }

    /// Close stdin, so the CLI exits after its current work, and wait for the reader to see
    /// the exit. If it lingers, the process is killed (it is the reader's `kill_on_drop` child).
    pub async fn close(&self) {
        drop(self.inner.stdin.lock().await.take());
        let reader = self.reader.lock().unwrap().take();
        if let Some(mut reader) = reader
            && tokio::time::timeout(EXIT_GRACE * 2, &mut reader)
                .await
                .is_err()
        {
            reader.abort();
        }
    }

    async fn request(&self, request: Value) -> Result<Value> {
        let id = format!(
            "nc_{}",
            self.inner.next_id.fetch_add(1, Ordering::SeqCst) + 1
        );
        let (tx, rx) = oneshot::channel();
        self.inner.pending.lock().unwrap().insert(id.clone(), tx);
        if let Err(e) = self.inner.write(&wire::control_request(&id, request)).await {
            self.inner.pending.lock().unwrap().remove(&id);
            return Err(e);
        }
        let resp = match tokio::time::timeout(CONTROL_TIMEOUT, rx).await {
            Ok(Ok(resp)) => resp,
            Ok(Err(_)) => return Err(Error::Closed),
            Err(_) => {
                self.inner.pending.lock().unwrap().remove(&id);
                return Err(Error::Timeout);
            }
        };
        if resp.subtype == "success" {
            Ok(resp.response.unwrap_or(Value::Null))
        } else {
            Err(Error::Refused(resp.error.unwrap_or(resp.subtype)))
        }
    }
}

/// Dropping a session without closing it kills the process: the reader task owns the child
/// (`kill_on_drop`) and is aborted, and the last handle on stdin goes with the session.
impl Drop for Session {
    fn drop(&mut self) {
        if let Some(reader) = self.reader.lock().unwrap().take() {
            reader.abort();
        }
    }
}

impl Inner {
    async fn write(&self, v: &Value) -> Result<()> {
        let line = v.to_string();
        let mut stdin = self.stdin.lock().await;
        let w = stdin.as_mut().ok_or(Error::Closed)?;
        if let Some(tap) = &self.tap {
            tap(Dir::Send, &line);
        }
        let r: std::io::Result<()> = async {
            w.write_all(line.as_bytes()).await?;
            w.write_all(b"\n").await?;
            w.flush().await
        }
        .await;
        r.map_err(|e| {
            if e.kind() == std::io::ErrorKind::BrokenPipe {
                Error::Closed
            } else {
                e.into()
            }
        })
    }

    /// Answer a control request the owner never sees.
    async fn answer(&self, request_id: &str, request: &Value) {
        let reply = match request["subtype"].as_str() {
            // We register no hooks; if one arrives anyway, let the call through unchanged.
            Some("hook_callback") => wire::control_success(request_id, json!({ "continue": true })),
            other => {
                tracing::warn!(subtype = ?other, "unsupported claude control request");
                wire::control_error(
                    request_id,
                    &format!("unsupported control request: {}", other.unwrap_or("?")),
                )
            }
        };
        // A failed write means the process is gone; the reader sees that next.
        let _ = self.write(&reply).await;
    }
}

async fn read_loop(
    inner: Arc<Inner>,
    stdout: Box<dyn AsyncRead + Send + Unpin>,
    child: Option<Child>,
    tail: Arc<Mutex<VecDeque<String>>>,
    tx: mpsc::UnboundedSender<Event>,
) {
    let emit = |e: Event| {
        let _ = tx.send(e);
    };
    let mut asm = Assembler::default();
    let mut warned_version = false;
    let mut lines = BufReader::new(stdout).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if let Some(tap) = &inner.tap {
            tap(Dir::Recv, &line);
        }
        let msg = match serde_json::from_str::<Incoming>(&line) {
            Ok(m) => m,
            Err(e) => {
                tracing::debug!(error = %e, "unparsed claude line");
                continue;
            }
        };
        match msg {
            Incoming::ControlResponse { response } => {
                if let Some(waiter) = inner.pending.lock().unwrap().remove(&response.request_id) {
                    let _ = waiter.send(response);
                }
            }
            Incoming::ControlRequest {
                request_id,
                request,
            } => {
                if request["subtype"] == "can_use_tool" {
                    let s = |k: &str| request.get(k).and_then(Value::as_str).map(str::to_owned);
                    let req = PermissionRequest {
                        id: request_id.clone(),
                        tool_name: s("tool_name").unwrap_or_default(),
                        tool_use_id: s("tool_use_id"),
                        input: request.get("input").cloned().unwrap_or(Value::Null),
                        description: s("description"),
                        suggestions: request
                            .get("permission_suggestions")
                            .cloned()
                            .unwrap_or(Value::Null),
                    };
                    inner
                        .permissions
                        .lock()
                        .unwrap()
                        .insert(request_id, req.clone());
                    emit(Event::PermissionRequest(req));
                } else {
                    inner.answer(&request_id, &request).await;
                }
            }
            Incoming::ControlCancelRequest { request_id } => {
                if inner
                    .permissions
                    .lock()
                    .unwrap()
                    .remove(&request_id)
                    .is_some()
                {
                    emit(Event::PermissionWithdrawn { id: request_id });
                }
            }
            Incoming::System(s) if s.subtype == "init" => {
                if let Some(v) = &s.claude_code_version
                    && v != crate::PINNED_VERSION
                    && !warned_version
                {
                    warned_version = true;
                    tracing::warn!(running = %v, pinned = crate::PINNED_VERSION, "claude version differs from the pin");
                }
                emit(Event::Init {
                    session_id: s.session_id.unwrap_or_default(),
                    model: s.model,
                    cwd: s.cwd,
                    version: s.claude_code_version,
                    capabilities: s.capabilities,
                });
            }
            Incoming::System(s) if s.subtype == "task_notification" => {
                emit(Event::TaskNotification {
                    summary: s.summary.unwrap_or_default(),
                });
            }
            Incoming::System(_) | Incoming::Other => {}
            Incoming::StreamEvent(se) => asm.stream_event(&se).into_iter().for_each(emit),
            Incoming::Assistant(a) => asm.assistant(&a).into_iter().for_each(emit),
            Incoming::User(u) => {
                for b in u.message["content"].as_array().into_iter().flatten() {
                    if b["type"] == "tool_result" {
                        emit(Event::ToolResult {
                            tool_use_id: b["tool_use_id"].as_str().unwrap_or_default().to_owned(),
                            parent_tool_use_id: u.parent_tool_use_id.clone(),
                            content: b.get("content").cloned().unwrap_or(Value::Null),
                            is_error: b["is_error"].as_bool().unwrap_or(false),
                        });
                    }
                }
            }
            Incoming::Result(r) => {
                asm.finish().into_iter().for_each(emit);
                let interrupting = inner.interrupting.swap(false, Ordering::SeqCst);
                let outcome = if !r.is_error {
                    Outcome::Completed
                } else if interrupting
                    || r.terminal_reason
                        .as_deref()
                        .is_some_and(|t| t.starts_with("aborted"))
                {
                    Outcome::Interrupted
                } else {
                    Outcome::Failed
                };
                emit(Event::TurnEnded(TurnEnd {
                    session_id: r.session_id,
                    outcome,
                    result: r.result,
                    errors: r.errors,
                    cost_usd: r.total_cost_usd,
                    duration_ms: r.duration_ms,
                    num_turns: r.num_turns,
                    denials: r.permission_denials,
                }));
            }
        }
    }
    // stdout closed: nothing more will be answered.
    asm.finish().into_iter().for_each(emit);
    inner.pending.lock().unwrap().clear();
    inner.permissions.lock().unwrap().clear();
    let code = match child {
        Some(mut c) => match tokio::time::timeout(EXIT_GRACE, c.wait()).await {
            Ok(Ok(status)) => status.code(),
            _ => {
                let _ = c.kill().await;
                None
            }
        },
        None => Some(0),
    };
    // Give the stderr reader a moment to drain the last lines.
    tokio::time::sleep(Duration::from_millis(20)).await;
    let stderr_tail = tail.lock().unwrap().iter().cloned().collect();
    emit(Event::Exited { code, stderr_tail });
}

async fn read_stderr(
    stderr: Box<dyn AsyncRead + Send + Unpin>,
    tail: Arc<Mutex<VecDeque<String>>>,
    tap: Option<Tap>,
) {
    let mut lines = BufReader::new(stderr).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if let Some(tap) = &tap {
            tap(Dir::Stderr, &line);
        }
        let mut t = tail.lock().unwrap();
        if t.len() == STDERR_TAIL {
            t.pop_front();
        }
        t.push_back(line);
    }
}
