//! One live ACP child process: JSON-RPC 2.0 reader loop, prompt execution, streaming
//! normalization into `nc_agent::Event`, and permission request handling.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nc_agent::{
    AgentSession, Block, BlockKey, BoxFuture, Decision, DeltaKind, Dir, Error, Event,
    McpServerConfig, Outcome, PermissionRequest, Result, Tap, Transport, TurnEnd,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::Child;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::wire::{self, Incoming, RpcError};

const STARTUP_TIMEOUT: Duration = Duration::from_secs(60);
const EXIT_GRACE: Duration = Duration::from_secs(10);
const STDERR_TAIL: usize = 50;

/// Options controlling an ACP session handshake.
#[derive(Debug, Clone)]
pub struct SessionOptions {
    pub cwd: PathBuf,
    pub add_dirs: Vec<PathBuf>,
    pub model: String,
    pub permission_mode: String,
    /// When `Some`, attempt `session/resume` with this id before falling back to `session/new`.
    pub resume_session_id: Option<String>,
    /// When `Some`, call `authenticate` with this method id before opening a session.
    pub auth_method_id: Option<String>,
    /// Client name reported in `initialize`.
    pub client_name: String,
    /// Stdio MCP servers passed to `session/new` and `session/resume`.
    pub mcp_servers: Vec<McpServerConfig>,
}

fn acp_mcp_servers_json(servers: &[McpServerConfig]) -> Value {
    let entries: Vec<Value> = servers
        .iter()
        .map(|s| {
            let env: Vec<Value> = s
                .env
                .iter()
                .map(|(k, v)| json!({ "name": k, "value": v }))
                .collect();
            json!({
                "name": s.name,
                "command": s.command.to_string_lossy(),
                "args": s.args,
                "env": env,
            })
        })
        .collect();
    Value::Array(entries)
}

#[derive(Debug, Clone)]
struct PendingPermission {
    rpc_id: Value,
    options: Vec<PermissionOption>,
}

#[derive(Debug, Clone)]
struct PermissionOption {
    option_id: String,
    kind: String,
}

/// Tracks the currently open streaming text/thinking block within a turn so consecutive
/// ACP `agent_message_chunk` / `agent_thought_chunk` notifications coalesce cleanly into
/// one `nc_agent` block.
#[derive(Default)]
struct StreamState {
    turn_seq: u64,
    next_block: u32,
    active: Option<ActiveBlock>,
    /// Active tool calls, by `toolCallId`, so updates can supply the final input/title.
    tools: HashMap<String, ToolState>,
}

struct ActiveBlock {
    key: BlockKey,
    kind: ActiveKind,
    text: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActiveKind {
    Text,
    Thinking,
}

struct ToolState {
    key: BlockKey,
    name: String,
    input: Value,
}

impl StreamState {
    fn message_id(&self) -> String {
        format!("acp_turn_{}", self.turn_seq)
    }

    fn begin_turn(&mut self) {
        self.turn_seq += 1;
        self.next_block = 0;
        self.active = None;
        self.tools.clear();
    }

    fn flush_active(&mut self, tx: &mpsc::UnboundedSender<Event>, aborted: bool) {
        if let Some(a) = self.active.take() {
            let block = match a.kind {
                ActiveKind::Text => Block::Text { text: a.text },
                ActiveKind::Thinking => Block::Thinking { text: a.text },
            };
            let _ = tx.send(Event::BlockDone {
                key: a.key,
                parent_tool_use_id: None,
                block,
                aborted,
            });
        }
    }

    fn push_chunk(&mut self, tx: &mpsc::UnboundedSender<Event>, kind: ActiveKind, text: &str) {
        if text.is_empty() {
            return;
        }
        let same = self.active.as_ref().is_some_and(|a| a.kind == kind);
        if !same {
            self.flush_active(tx, false);
            let index = self.next_block;
            self.next_block += 1;
            let key = BlockKey {
                message_id: self.message_id(),
                index,
            };
            let block = match kind {
                ActiveKind::Text => Block::Text {
                    text: String::new(),
                },
                ActiveKind::Thinking => Block::Thinking {
                    text: String::new(),
                },
            };
            let _ = tx.send(Event::BlockStarted {
                key: key.clone(),
                parent_tool_use_id: None,
                block,
            });
            self.active = Some(ActiveBlock {
                key,
                kind,
                text: String::new(),
            });
        }
        if let Some(a) = self.active.as_mut() {
            a.text.push_str(text);
            let _ = tx.send(Event::Delta {
                key: a.key.clone(),
                kind: match kind {
                    ActiveKind::Text => DeltaKind::Text,
                    ActiveKind::Thinking => DeltaKind::Thinking,
                },
                text: text.to_owned(),
            });
        }
    }
}

pub struct AcpSession {
    inner: Arc<Inner>,
    reader: Mutex<Option<JoinHandle<()>>>,
}

struct Inner {
    stdin: tokio::sync::Mutex<Option<Box<dyn AsyncWrite + Send + Unpin>>>,
    pending: Mutex<HashMap<u64, oneshot::Sender<std::result::Result<Value, RpcError>>>>,
    /// In-flight `session/prompt` RPC ids, handled synchronously in `read_loop` so `BlockDone`
    /// and `TurnEnded` are guaranteed to precede `Exited`.
    prompts: Mutex<HashMap<u64, String>>,
    permissions: Mutex<HashMap<String, PendingPermission>>,
    stream: Mutex<StreamState>,
    session_id: Mutex<String>,
    events: mpsc::UnboundedSender<Event>,
    next_id: AtomicU64,
    next_perm: AtomicU64,
    tap: Option<Tap>,
}

impl AcpSession {
    /// Start an ACP process, run `initialize` (+ optional `authenticate`), open or resume
    /// a session, and return the live [`AcpSession`] and normalized event stream.
    pub async fn start(
        t: Transport,
        opts: SessionOptions,
        tap: Option<Tap>,
    ) -> Result<(AcpSession, mpsc::UnboundedReceiver<Event>)> {
        let (tx, rx) = mpsc::unbounded_channel();
        let inner = Arc::new(Inner {
            stdin: tokio::sync::Mutex::new(Some(t.stdin)),
            pending: Mutex::default(),
            prompts: Mutex::default(),
            permissions: Mutex::default(),
            stream: Mutex::default(),
            session_id: Mutex::new(String::new()),
            events: tx.clone(),
            next_id: AtomicU64::new(0),
            next_perm: AtomicU64::new(0),
            tap,
        });
        let tail = Arc::new(Mutex::new(VecDeque::new()));
        if let Some(stderr) = t.stderr {
            tokio::spawn(read_stderr(stderr, tail.clone(), inner.tap.clone()));
        }
        let reader = tokio::spawn(read_loop(inner.clone(), t.stdout, t.child, tail, tx));
        let session = AcpSession {
            inner,
            reader: Mutex::new(Some(reader)),
        };

        let init = session
            .request(
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientCapabilities": {
                        "fs": { "readTextFile": false, "writeTextFile": false },
                        "terminal": false,
                    },
                    "clientInfo": {
                        "name": opts.client_name,
                        "title": opts.client_name,
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                }),
                Some(STARTUP_TIMEOUT),
            )
            .await?;

        if let Some(method_id) = &opts.auth_method_id {
            session
                .request(
                    "authenticate",
                    json!({ "methodId": method_id }),
                    Some(STARTUP_TIMEOUT),
                )
                .await?;
        }

        let cwd_str = opts.cwd.to_string_lossy().into_owned();
        let add_dirs: Vec<String> = opts
            .add_dirs
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();

        let mcp_servers = acp_mcp_servers_json(&opts.mcp_servers);
        let opened = match &opts.resume_session_id {
            Some(existing) if !existing.is_empty() => {
                let mut params = json!({
                    "sessionId": existing,
                    "cwd": cwd_str,
                    "mcpServers": mcp_servers.clone(),
                });
                if !add_dirs.is_empty() {
                    params["additionalDirectories"] = json!(add_dirs);
                }
                match session
                    .request("session/resume", params, Some(STARTUP_TIMEOUT))
                    .await
                {
                    Ok(mut v) => {
                        if v.get("sessionId").is_none() {
                            v["sessionId"] = json!(existing);
                        }
                        v
                    }
                    Err(e) => {
                        tracing::info!(session_id = %existing, %e, "ACP session/resume failed; starting fresh session");
                        session
                            .open_new_session(&cwd_str, &add_dirs, mcp_servers.clone())
                            .await?
                    }
                }
            }
            _ => {
                session
                    .open_new_session(&cwd_str, &add_dirs, mcp_servers)
                    .await?
            }
        };

        let session_id = opened["sessionId"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| Error::Refused("ACP session response had no sessionId".into()))?
            .to_owned();
        *session.inner.session_id.lock().unwrap() = session_id.clone();

        if !opts.model.is_empty() && opts.model != "default" {
            let set_res = session
                .request(
                    "session/set_config_option",
                    json!({
                        "sessionId": session_id,
                        "configId": "model",
                        "value": opts.model,
                    }),
                    Some(STARTUP_TIMEOUT),
                )
                .await;
            if let Err(e) = set_res {
                tracing::warn!(model = %opts.model, %e, "ACP session/set_config_option(model) refused");
            }
        }

        let available_modes: Option<Vec<String>> = opened
            .get("modes")
            .and_then(|m| m.get("availableModes"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|m| m.get("id").and_then(Value::as_str).map(str::to_owned))
                    .collect()
            })
            .filter(|v: &Vec<String>| !v.is_empty());

        // Resume preserves the old mode. Explicitly reset even to default, and never
        // expose a session to the engine if the provider refused the requested policy.
        // For native `"auto"`, if the ACP agent does not advertise or refuses it, fall back
        // conservatively to `"default"` and surface the fallback clearly rather than emulating.
        let mut fallback_reason: Option<String> = None;
        match opts.permission_mode.as_str() {
            "default" | "plan" | "acceptEdits" => {
                let mode = match opts.permission_mode.as_str() {
                    "default" => "default",
                    "plan" => "plan",
                    _ => "accept-edits",
                };
                session
                    .request(
                        "session/set_mode",
                        json!({ "sessionId": session_id, "modeId": mode }),
                        Some(STARTUP_TIMEOUT),
                    )
                    .await?;
            }
            "auto" => {
                let advertised = available_modes
                    .as_ref()
                    .is_none_or(|ms| ms.iter().any(|m| m == "auto"));
                if !advertised {
                    session
                        .request(
                            "session/set_mode",
                            json!({ "sessionId": session_id, "modeId": "default" }),
                            Some(STARTUP_TIMEOUT),
                        )
                        .await?;
                    fallback_reason = Some(format!(
                        "ACP provider did not advertise native auto mode (available: {}); fell back to conservative default mode",
                        available_modes.unwrap_or_default().join(", ")
                    ));
                } else if let Err(e) = session
                    .request(
                        "session/set_mode",
                        json!({ "sessionId": session_id, "modeId": "auto" }),
                        Some(STARTUP_TIMEOUT),
                    )
                    .await
                {
                    session
                        .request(
                            "session/set_mode",
                            json!({ "sessionId": session_id, "modeId": "default" }),
                            Some(STARTUP_TIMEOUT),
                        )
                        .await?;
                    fallback_reason = Some(format!(
                        "ACP provider refused native auto mode ({e}); fell back to conservative default mode"
                    ));
                }
            }
            "bypassPermissions" => {
                const BYPASS_CANDIDATES: &[&str] =
                    &["bypassPermissions", "bypass", "yolo", "turbo"];
                let chosen = match &available_modes {
                    Some(ms) => BYPASS_CANDIDATES
                        .iter()
                        .find(|cand| ms.iter().any(|m| m == *cand))
                        .copied()
                        .ok_or_else(|| {
                            Error::Refused(format!(
                                "ACP provider does not advertise a full-access/bypass mode (available: {})",
                                ms.join(", ")
                            ))
                        })?,
                    None => "bypass",
                };
                session
                    .request(
                        "session/set_mode",
                        json!({ "sessionId": session_id, "modeId": chosen }),
                        Some(STARTUP_TIMEOUT),
                    )
                    .await?;
            }
            other => {
                return Err(Error::Refused(format!(
                    "unsupported ACP permission mode {other:?}"
                )));
            }
        }

        let version = init["agentInfo"]["version"].as_str().map(str::to_owned);
        let _ = session.inner.events.send(Event::Init {
            session_id,
            model: Some(opts.model),
            cwd: Some(cwd_str),
            version,
            capabilities: Vec::new(),
        });
        if let Some(reason) = fallback_reason {
            let _ = session.inner.events.send(Event::ModeFallback {
                requested: "auto".into(),
                effective: "default".into(),
                reason,
            });
        }

        Ok((session, rx))
    }

    /// Run `initialize` + `authenticate` against an ACP transport to check whether the
    /// account is signed in, without opening a session.
    pub async fn probe_auth(t: Transport, auth_method_id: &str, client_name: &str) -> Result<()> {
        let (tx, _rx) = mpsc::unbounded_channel();
        let inner = Arc::new(Inner {
            stdin: tokio::sync::Mutex::new(Some(t.stdin)),
            pending: Mutex::default(),
            prompts: Mutex::default(),
            permissions: Mutex::default(),
            stream: Mutex::default(),
            session_id: Mutex::new(String::new()),
            events: tx.clone(),
            next_id: AtomicU64::new(0),
            next_perm: AtomicU64::new(0),
            tap: None,
        });
        let tail = Arc::new(Mutex::new(VecDeque::new()));
        if let Some(stderr) = t.stderr {
            tokio::spawn(read_stderr(stderr, tail.clone(), None));
        }
        let reader = tokio::spawn(read_loop(inner.clone(), t.stdout, t.child, tail, tx));
        let session = AcpSession {
            inner,
            reader: Mutex::new(Some(reader)),
        };
        session
            .request(
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientCapabilities": {},
                    "clientInfo": {
                        "name": client_name,
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                }),
                Some(STARTUP_TIMEOUT),
            )
            .await?;
        let auth_res = session
            .request(
                "authenticate",
                json!({ "methodId": auth_method_id }),
                Some(STARTUP_TIMEOUT),
            )
            .await
            .map(drop);
        session.close().await;
        auth_res
    }

    async fn open_new_session(
        &self,
        cwd: &str,
        add_dirs: &[String],
        mcp_servers: Value,
    ) -> Result<Value> {
        let mut params = json!({
            "cwd": cwd,
            "mcpServers": mcp_servers,
        });
        if !add_dirs.is_empty() {
            params["additionalDirectories"] = json!(add_dirs);
        }
        self.request("session/new", params, Some(STARTUP_TIMEOUT))
            .await
    }

    /// Current ACP session id assigned by the agent.
    pub fn session_id(&self) -> String {
        self.inner.session_id.lock().unwrap().clone()
    }

    /// Start a prompt turn. In ACP, `session/prompt` stays open until the turn finishes;
    /// `read_loop` handles its response synchronously so `BlockDone` and `TurnEnded` are
    /// always emitted in strict wire order before `Exited`.
    pub async fn send(&self, text: &str) -> Result<()> {
        let session_id = self.session_id();
        self.inner.stream.lock().unwrap().begin_turn();
        let id = self.inner.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        self.inner
            .prompts
            .lock()
            .unwrap()
            .insert(id, session_id.clone());
        let msg = wire::request(
            id,
            "session/prompt",
            json!({
                "sessionId": session_id,
                "prompt": [{ "type": "text", "text": text }],
            }),
        );
        if let Err(e) = self.inner.write(&msg).await {
            self.inner.prompts.lock().unwrap().remove(&id);
            return Err(e);
        }
        Ok(())
    }

    pub async fn interrupt(&self) -> Result<()> {
        let session_id = self.session_id();
        self.inner
            .write(&wire::notification(
                "session/cancel",
                json!({ "sessionId": session_id }),
            ))
            .await
    }

    pub async fn respond(&self, request_id: &str, decision: Decision) -> Result<()> {
        let pending = self
            .inner
            .permissions
            .lock()
            .unwrap()
            .remove(request_id)
            .ok_or_else(|| Error::UnknownRequest(request_id.to_owned()))?;
        let (outcome, interrupt) = match decision {
            Decision::Allow { .. } => {
                let option = pick_option(&pending.options, &["allow_once", "allow_always"])
                    .or_else(|| pending.options.first());
                let body = match option {
                    Some(opt) => json!({ "outcome": "selected", "optionId": opt.option_id }),
                    None => json!({ "outcome": "cancelled" }),
                };
                (body, false)
            }
            Decision::Deny { interrupt, .. } => {
                let option = pick_option(&pending.options, &["reject_once", "reject_always"]);
                let body = match option {
                    Some(opt) => json!({ "outcome": "selected", "optionId": opt.option_id }),
                    None => json!({ "outcome": "cancelled" }),
                };
                (body, interrupt)
            }
        };
        self.inner
            .write(&wire::response_ok(
                pending.rpc_id,
                json!({ "outcome": outcome }),
            ))
            .await?;
        if interrupt {
            let _ = self.interrupt().await;
        }
        Ok(())
    }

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

    pub async fn kill(&self) {
        drop(self.inner.stdin.lock().await.take());
        if let Some(reader) = self.reader.lock().unwrap().take() {
            reader.abort();
        }
    }

    async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Option<Duration>,
    ) -> Result<Value> {
        let id = self.inner.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        let (tx, rx) = oneshot::channel();
        self.inner.pending.lock().unwrap().insert(id, tx);
        if let Err(e) = self.inner.write(&wire::request(id, method, params)).await {
            self.inner.pending.lock().unwrap().remove(&id);
            return Err(e);
        }
        let resp = match timeout {
            Some(d) => match tokio::time::timeout(d, rx).await {
                Ok(Ok(r)) => r,
                Ok(Err(_)) => return Err(Error::Closed),
                Err(_) => {
                    self.inner.pending.lock().unwrap().remove(&id);
                    return Err(Error::Timeout);
                }
            },
            None => rx.await.map_err(|_| Error::Closed)?,
        };
        resp.map_err(|e| Error::Refused(format!("ACP error {}: {}", e.code, e.message)))
    }
}

impl Drop for AcpSession {
    fn drop(&mut self) {
        if let Some(reader) = self.reader.lock().unwrap().take() {
            reader.abort();
        }
    }
}

impl AgentSession for AcpSession {
    fn send<'a>(&'a self, text: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(self.send(text))
    }

    fn interrupt(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(self.interrupt())
    }

    fn respond<'a>(&'a self, request_id: &'a str, decision: Decision) -> BoxFuture<'a, Result<()>> {
        Box::pin(self.respond(request_id, decision))
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(self.close())
    }

    fn kill(&self) -> BoxFuture<'_, ()> {
        Box::pin(self.kill())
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
        if let Err(e) = r {
            *stdin = None;
            return Err(Error::Io(e));
        }
        Ok(())
    }
}

fn pick_option<'a>(
    options: &'a [PermissionOption],
    kinds: &[&str],
) -> Option<&'a PermissionOption> {
    for kind in kinds {
        if let Some(opt) = options.iter().find(|o| o.kind == *kind) {
            return Some(opt);
        }
    }
    None
}

async fn read_loop(
    inner: Arc<Inner>,
    stdout: Box<dyn AsyncRead + Send + Unpin>,
    mut child: Option<Child>,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
    tx: mpsc::UnboundedSender<Event>,
) {
    let mut lines = BufReader::new(stdout).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if let Some(tap) = &inner.tap {
            tap(Dir::Recv, &line);
        }
        let Some(msg) = wire::parse_line(&line) else {
            continue;
        };
        match msg {
            Incoming::Response { id, result, error } => {
                if let Some(session_id) = inner.prompts.lock().unwrap().remove(&id) {
                    let (outcome, error_text) = match error {
                        Some(rpc_err) => (Outcome::Failed, Some(rpc_err.message)),
                        None => {
                            let stop = result
                                .as_ref()
                                .and_then(|r| r.get("stopReason"))
                                .and_then(Value::as_str)
                                .unwrap_or("end_turn");
                            match stop {
                                "cancelled" => (Outcome::Interrupted, None),
                                _ => (Outcome::Completed, None),
                            }
                        }
                    };
                    let aborted = outcome != Outcome::Completed;
                    inner.stream.lock().unwrap().flush_active(&tx, aborted);
                    let _ = tx.send(Event::TurnEnded(TurnEnd {
                        session_id,
                        outcome,
                        result: error_text.clone(),
                        errors: error_text.into_iter().collect(),
                        cost_usd: None,
                        duration_ms: None,
                        num_turns: None,
                        denials: Vec::new(),
                    }));
                } else if let Some(waiter) = inner.pending.lock().unwrap().remove(&id) {
                    let reply = match error {
                        Some(err) => Err(err),
                        None => Ok(result.unwrap_or(Value::Null)),
                    };
                    let _ = waiter.send(reply);
                }
            }
            Incoming::Request { id, method, params } => {
                handle_request(&inner, id, &method, params, &tx).await;
            }
            Incoming::Notification { method, params } => {
                if method == "session/update" {
                    handle_update(&inner, params, &tx);
                }
            }
        }
    }

    // Wake any pending RPC callers and withdraw open permission requests.
    inner.pending.lock().unwrap().clear();
    let open_perms: Vec<String> = inner
        .permissions
        .lock()
        .unwrap()
        .drain()
        .map(|(k, _)| k)
        .collect();
    for id in open_perms {
        let _ = tx.send(Event::PermissionWithdrawn { id });
    }

    let code = if let Some(mut c) = child.take() {
        match tokio::time::timeout(EXIT_GRACE, c.wait()).await {
            Ok(Ok(status)) => status.code(),
            _ => {
                let _ = c.kill().await;
                let _ = c.wait().await;
                None
            }
        }
    } else {
        None
    };
    let tail: Vec<String> = stderr_tail.lock().unwrap().iter().cloned().collect();
    let _ = tx.send(Event::Exited {
        code,
        stderr_tail: tail,
    });
}

async fn handle_request(
    inner: &Inner,
    rpc_id: Value,
    method: &str,
    params: Value,
    tx: &mpsc::UnboundedSender<Event>,
) {
    if method != "session/request_permission" {
        let _ = inner
            .write(&wire::response_err(
                rpc_id,
                -32601,
                &format!("method not supported by client: {method}"),
            ))
            .await;
        return;
    }
    let tool_call = &params["toolCall"];
    let tool_use_id = tool_call["toolCallId"].as_str().map(str::to_owned);
    let title = tool_call["title"]
        .as_str()
        .or_else(|| tool_call["kind"].as_str())
        .unwrap_or("Tool")
        .to_owned();
    let input = tool_call
        .get("rawInput")
        .cloned()
        .unwrap_or(Value::Object(Default::default()));
    let options: Vec<PermissionOption> = params["options"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|o| {
                    Some(PermissionOption {
                        option_id: o["optionId"].as_str()?.to_owned(),
                        kind: o["kind"].as_str().unwrap_or("").to_owned(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let perm_id = format!(
        "acp_perm_{}",
        inner.next_perm.fetch_add(1, Ordering::SeqCst) + 1
    );
    inner
        .permissions
        .lock()
        .unwrap()
        .insert(perm_id.clone(), PendingPermission { rpc_id, options });
    let _ = tx.send(Event::PermissionRequest(PermissionRequest {
        id: perm_id,
        tool_name: title.clone(),
        tool_use_id,
        input,
        description: Some(title),
        suggestions: Value::Null,
    }));
}

fn handle_update(inner: &Inner, params: Value, tx: &mpsc::UnboundedSender<Event>) {
    let update = params.get("update").unwrap_or(&params);
    let kind = update
        .get("sessionUpdate")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut st = inner.stream.lock().unwrap();
    match kind {
        "agent_message_chunk" => {
            if let Some(text) = extract_content_text(&update["content"]) {
                st.push_chunk(tx, ActiveKind::Text, &text);
            }
        }
        "agent_thought_chunk" => {
            if let Some(text) = extract_content_text(&update["content"]) {
                st.push_chunk(tx, ActiveKind::Thinking, &text);
            }
        }
        "tool_call" => {
            st.flush_active(tx, false);
            let tool_id = update["toolCallId"]
                .as_str()
                .unwrap_or("acp_tool")
                .to_owned();
            let name = update["title"]
                .as_str()
                .or_else(|| update["kind"].as_str())
                .unwrap_or("Tool")
                .to_owned();
            let input = update
                .get("rawInput")
                .cloned()
                .unwrap_or(Value::Object(Default::default()));
            let index = st.next_block;
            st.next_block += 1;
            let key = BlockKey {
                message_id: st.message_id(),
                index,
            };
            st.tools.insert(
                tool_id.clone(),
                ToolState {
                    key: key.clone(),
                    name: name.clone(),
                    input: input.clone(),
                },
            );
            let _ = tx.send(Event::BlockStarted {
                key,
                parent_tool_use_id: None,
                block: Block::ToolUse {
                    id: tool_id,
                    name,
                    input,
                },
            });
        }
        "tool_call_update" => {
            let Some(tool_id) = update["toolCallId"].as_str() else {
                return;
            };
            let status = update["status"].as_str().unwrap_or("");
            if let Some(tool) = st.tools.get_mut(tool_id) {
                if let Some(raw_in) = update.get("rawInput")
                    && !raw_in.is_null()
                {
                    tool.input = raw_in.clone();
                }
                if let Some(title) = update["title"].as_str()
                    && !title.is_empty()
                {
                    tool.name = title.to_owned();
                }
            }
            if status == "completed" || status == "failed" {
                if let Some(tool) = st.tools.remove(tool_id) {
                    let _ = tx.send(Event::BlockDone {
                        key: tool.key,
                        parent_tool_use_id: None,
                        block: Block::ToolUse {
                            id: tool_id.to_owned(),
                            name: tool.name,
                            input: tool.input,
                        },
                        aborted: false,
                    });
                }
                let content = extract_tool_result(update);
                let _ = tx.send(Event::ToolResult {
                    tool_use_id: tool_id.to_owned(),
                    parent_tool_use_id: None,
                    content,
                    is_error: status == "failed",
                });
            }
        }
        _ => {}
    }
}

fn extract_content_text(v: &Value) -> Option<String> {
    if let Some(s) = v.as_str() {
        return Some(s.to_owned());
    }
    if let Some(s) = v.get("text").and_then(Value::as_str) {
        return Some(s.to_owned());
    }
    if let Some(arr) = v.as_array() {
        let mut out = String::new();
        for item in arr {
            if let Some(s) = extract_content_text(item) {
                out.push_str(&s);
            }
        }
        if !out.is_empty() {
            return Some(out);
        }
    }
    None
}

fn extract_tool_result(update: &Value) -> Value {
    if let Some(arr) = update.get("content").and_then(Value::as_array) {
        let mut parts = Vec::new();
        for item in arr {
            if let Some(inner) = item.get("content")
                && let Some(t) = extract_content_text(inner)
            {
                parts.push(t);
            } else if let Some(t) = extract_content_text(item) {
                parts.push(t);
            }
        }
        if !parts.is_empty() {
            return Value::String(parts.join("\n"));
        }
    }
    if let Some(raw) = update.get("rawOutput")
        && !raw.is_null()
    {
        return raw.clone();
    }
    Value::String(String::new())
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
