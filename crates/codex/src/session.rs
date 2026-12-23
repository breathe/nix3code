//! One live `codex app-server --stdio` child process: JSON-RPC reader loop, turn execution,
//! streaming normalization into `nc_agent::Event`, and explicit user approval handling.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nc_agent::{
    AgentSession, AuthStatus, Block, BlockKey, BoxFuture, Decision, DeltaKind, Dir, Error, Event,
    McpServerConfig, Outcome, PermissionRequest, Result, Tap, Transport, TurnEnd,
};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::Child;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::wire::{self, Incoming, RpcError};

const STARTUP_TIMEOUT: Duration = Duration::from_secs(60);
const EXIT_GRACE: Duration = Duration::from_secs(10);
const STDERR_TAIL: usize = 50;

/// Options controlling a `codex app-server` session handshake.
#[derive(Debug, Clone)]
pub struct SessionOptions {
    pub cwd: PathBuf,
    pub add_dirs: Vec<PathBuf>,
    pub model: String,
    pub permission_mode: String,
    /// When `Some`, attempt `thread/resume` with this id before falling back to `thread/start`.
    pub resume_session_id: Option<String>,
    /// Client name reported in `initialize`.
    pub client_name: String,
    /// Stdio MCP servers passed via `config.mcp_servers`.
    pub mcp_servers: Vec<McpServerConfig>,
    /// True when the host already confines `codex app-server` in a non-nestable outer OS
    /// sandbox (macOS Seatbelt). Sends `sandboxPolicy: { type: "externalSandbox", ... }` on
    /// turns so Codex does not fail with nested `sandbox_apply` EPERM while keeping
    /// `approvalPolicy` and `approvalsReviewer` (`user` / `auto_review`) intact.
    pub externally_confined: bool,
}

/// Fail-closed mapping from nix3code's permission mode to Codex's
/// `(approvalPolicy, sandbox, approvalsReviewer)`.
///
/// `"auto"` uses Codex's native `on-request` + `workspace-write` + `auto_review` guardian
/// reviewer; `"bypassPermissions"` is a separate explicit choice. Every other mode keeps
/// `approvalsReviewer = "user"` so nothing is auto-approved behind the user's back.
pub(crate) fn policy_for_mode(mode: &str) -> (&'static str, &'static str, &'static str) {
    match mode {
        "plan" => ("untrusted", "read-only", "user"),
        "acceptEdits" => ("on-request", "workspace-write", "user"),
        "auto" => ("on-request", "workspace-write", "auto_review"),
        "bypassPermissions" => ("never", "danger-full-access", "user"),
        // "default" and any unrecognized mode fail closed.
        _ => ("untrusted", "workspace-write", "user"),
    }
}

fn codex_config_overrides(servers: &[McpServerConfig], add_dirs: &[PathBuf]) -> Option<Value> {
    let mut cfg = Map::new();
    if !servers.is_empty() {
        let mut mcp = Map::new();
        for s in servers {
            let env: Map<String, Value> = s
                .env
                .iter()
                .map(|(k, v)| (k.clone(), Value::String(v.clone())))
                .collect();
            mcp.insert(
                s.name.clone(),
                json!({
                    "command": s.command.to_string_lossy(),
                    "args": s.args,
                    "env": env,
                }),
            );
        }
        cfg.insert("mcp_servers".into(), Value::Object(mcp));
    }
    if !add_dirs.is_empty() {
        let dirs: Vec<Value> = add_dirs
            .iter()
            .map(|d| Value::String(d.to_string_lossy().into_owned()))
            .collect();
        cfg.insert(
            "sandbox_workspace_write".into(),
            json!({ "writable_roots": dirs }),
        );
    }
    (!cfg.is_empty()).then_some(Value::Object(cfg))
}

#[derive(Debug, Clone)]
enum ApprovalKind {
    CommandExecution,
    FileChange,
    Permissions { requested_permissions: Value },
    UserInput,
}

#[derive(Debug, Clone)]
struct PendingApproval {
    rpc_id: Value,
    kind: ApprovalKind,
    tool_name: String,
    input: Value,
}

/// Tracks open streaming text/thinking blocks and tool items within one turn.
#[derive(Default)]
struct StreamState {
    turn_seq: u64,
    active_turn_id: Option<String>,
    next_block: u32,
    /// Open text/thinking blocks by Codex `itemId`.
    text_blocks: HashMap<String, ActiveText>,
    /// Open tool-use items by Codex `itemId`.
    tools: HashMap<String, ActiveTool>,
    /// Last assistant text seen during the turn (used for `TurnEnd::result`).
    last_text: Option<String>,
    /// Tool approvals explicitly refused by the user during this turn.
    denials: Vec<Value>,
}

struct ActiveText {
    key: BlockKey,
    kind: TextKind,
    text: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TextKind {
    Text,
    Thinking,
}

struct ActiveTool {
    key: BlockKey,
    name: String,
    input: Value,
    output: String,
}

impl StreamState {
    fn message_id(&self) -> String {
        format!("codex_turn_{}", self.turn_seq)
    }

    fn begin_turn(&mut self, turn_id: Option<String>) {
        self.turn_seq += 1;
        self.active_turn_id = turn_id;
        self.next_block = 0;
        self.text_blocks.clear();
        self.tools.clear();
        self.last_text = None;
        self.denials.clear();
    }

    fn push_delta(
        &mut self,
        tx: &mpsc::UnboundedSender<Event>,
        item_id: &str,
        kind: TextKind,
        delta: &str,
    ) {
        if delta.is_empty() {
            return;
        }
        if !self.text_blocks.contains_key(item_id) {
            let index = self.next_block;
            self.next_block += 1;
            let key = BlockKey {
                message_id: self.message_id(),
                index,
            };
            let block = match kind {
                TextKind::Text => Block::Text {
                    text: String::new(),
                },
                TextKind::Thinking => Block::Thinking {
                    text: String::new(),
                },
            };
            let _ = tx.send(Event::BlockStarted {
                key: key.clone(),
                parent_tool_use_id: None,
                block,
            });
            self.text_blocks.insert(
                item_id.to_owned(),
                ActiveText {
                    key,
                    kind,
                    text: String::new(),
                },
            );
        }
        let entry = self.text_blocks.get_mut(item_id).expect("just inserted");
        entry.text.push_str(delta);
        if kind == TextKind::Text {
            self.last_text = Some(entry.text.clone());
        }
        let _ = tx.send(Event::Delta {
            key: entry.key.clone(),
            kind: match kind {
                TextKind::Text => DeltaKind::Text,
                TextKind::Thinking => DeltaKind::Thinking,
            },
            text: delta.to_owned(),
        });
    }

    fn finish_text(
        &mut self,
        tx: &mpsc::UnboundedSender<Event>,
        item_id: &str,
        kind: TextKind,
        final_text: Option<&str>,
    ) {
        if let Some(mut active) = self.text_blocks.remove(item_id) {
            if let Some(t) = final_text
                && !t.is_empty()
            {
                active.text = t.to_owned();
            }
            if active.kind == TextKind::Text && !active.text.is_empty() {
                self.last_text = Some(active.text.clone());
            }
            let block = match active.kind {
                TextKind::Text => Block::Text { text: active.text },
                TextKind::Thinking => Block::Thinking { text: active.text },
            };
            let _ = tx.send(Event::BlockDone {
                key: active.key,
                parent_tool_use_id: None,
                block,
                aborted: false,
            });
        } else if let Some(t) = final_text
            && !t.is_empty()
        {
            let index = self.next_block;
            self.next_block += 1;
            let key = BlockKey {
                message_id: self.message_id(),
                index,
            };
            let block = match kind {
                TextKind::Text => {
                    self.last_text = Some(t.to_owned());
                    Block::Text { text: t.to_owned() }
                }
                TextKind::Thinking => Block::Thinking { text: t.to_owned() },
            };
            let _ = tx.send(Event::BlockStarted {
                key: key.clone(),
                parent_tool_use_id: None,
                block: block.clone(),
            });
            let _ = tx.send(Event::BlockDone {
                key,
                parent_tool_use_id: None,
                block,
                aborted: false,
            });
        }
    }

    fn start_tool(
        &mut self,
        tx: &mpsc::UnboundedSender<Event>,
        item_id: &str,
        name: String,
        input: Value,
    ) {
        if self.tools.contains_key(item_id) {
            return;
        }
        let index = self.next_block;
        self.next_block += 1;
        let key = BlockKey {
            message_id: self.message_id(),
            index,
        };
        let _ = tx.send(Event::BlockStarted {
            key: key.clone(),
            parent_tool_use_id: None,
            block: Block::ToolUse {
                id: item_id.to_owned(),
                name: name.clone(),
                input: input.clone(),
            },
        });
        self.tools.insert(
            item_id.to_owned(),
            ActiveTool {
                key,
                name,
                input: input.clone(),
                output: String::new(),
            },
        );
    }

    fn append_tool_output(&mut self, item_id: &str, delta: &str) {
        if let Some(t) = self.tools.get_mut(item_id) {
            t.output.push_str(delta);
        }
    }

    fn finish_tool(
        &mut self,
        tx: &mpsc::UnboundedSender<Event>,
        item_id: &str,
        name: String,
        input: Value,
        output: Value,
        is_error: bool,
    ) {
        let tool = self.tools.remove(item_id).unwrap_or_else(|| {
            let index = self.next_block;
            self.next_block += 1;
            let key = BlockKey {
                message_id: self.message_id(),
                index,
            };
            let _ = tx.send(Event::BlockStarted {
                key: key.clone(),
                parent_tool_use_id: None,
                block: Block::ToolUse {
                    id: item_id.to_owned(),
                    name: name.clone(),
                    input: input.clone(),
                },
            });
            ActiveTool {
                key,
                name,
                input: input.clone(),
                output: String::new(),
            }
        });
        let final_input = if input.is_null() { tool.input } else { input };
        let final_output = if output.is_null() && !tool.output.is_empty() {
            Value::String(tool.output)
        } else {
            output
        };
        let _ = tx.send(Event::BlockDone {
            key: tool.key,
            parent_tool_use_id: None,
            block: Block::ToolUse {
                id: item_id.to_owned(),
                name: tool.name,
                input: final_input,
            },
            aborted: false,
        });
        let _ = tx.send(Event::ToolResult {
            tool_use_id: item_id.to_owned(),
            parent_tool_use_id: None,
            content: final_output,
            is_error,
        });
    }

    fn flush_all(&mut self, tx: &mpsc::UnboundedSender<Event>, aborted: bool) {
        let mut remaining: Vec<ActiveText> = self.text_blocks.drain().map(|(_, v)| v).collect();
        remaining.sort_by_key(|a| a.key.index);
        for active in remaining {
            if active.kind == TextKind::Text && !active.text.is_empty() {
                self.last_text = Some(active.text.clone());
            }
            let block = match active.kind {
                TextKind::Text => Block::Text { text: active.text },
                TextKind::Thinking => Block::Thinking { text: active.text },
            };
            let _ = tx.send(Event::BlockDone {
                key: active.key,
                parent_tool_use_id: None,
                block,
                aborted,
            });
        }
        let mut remaining_tools: Vec<(String, ActiveTool)> = self.tools.drain().collect();
        remaining_tools.sort_by_key(|(_, t)| t.key.index);
        for (id, tool) in remaining_tools {
            let _ = tx.send(Event::BlockDone {
                key: tool.key,
                parent_tool_use_id: None,
                block: Block::ToolUse {
                    id,
                    name: tool.name,
                    input: tool.input,
                },
                aborted,
            });
        }
    }
}

struct Shared {
    writer: tokio::sync::Mutex<Option<Box<dyn AsyncWrite + Send + Unpin>>>,
    next_id: AtomicU64,
    pending_rpc: Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>,
    pending_approvals: Mutex<HashMap<String, PendingApproval>>,
    stream: Mutex<StreamState>,
    events: mpsc::UnboundedSender<Event>,
    tap: Option<Tap>,
    child: tokio::sync::Mutex<Option<Child>>,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
    session_id: Mutex<String>,
    effective_mode: Mutex<String>,
    turn_errors: Mutex<Vec<String>>,
    /// Verbatim `GuardianAssessmentEvent` payloads captured from `codex/event/guardian_assessment`.
    guardian_events: Mutex<HashMap<String, Value>>,
}

/// One live `codex app-server --stdio` session.
pub struct CodexSession {
    shared: Arc<Shared>,
    opts: SessionOptions,
    reader_task: Mutex<Option<JoinHandle<()>>>,
}

impl CodexSession {
    /// Start a Codex session over `transport`, performing `initialize`, `initialized`, and
    /// `thread/resume` (falling back to `thread/start`) or `thread/start`.
    pub async fn start(
        transport: Transport,
        opts: SessionOptions,
        tap: Option<Tap>,
    ) -> Result<(Self, mpsc::UnboundedReceiver<Event>)> {
        let (tx, rx) = mpsc::unbounded_channel();
        let stderr_tail = Arc::new(Mutex::new(VecDeque::with_capacity(STDERR_TAIL)));
        if let Some(stderr) = transport.stderr {
            spawn_stderr_reader(stderr, stderr_tail.clone(), tap.clone());
        }
        let shared = Arc::new(Shared {
            writer: tokio::sync::Mutex::new(Some(transport.stdin)),
            next_id: AtomicU64::new(1),
            pending_rpc: Mutex::default(),
            pending_approvals: Mutex::default(),
            stream: Mutex::default(),
            events: tx,
            tap,
            child: tokio::sync::Mutex::new(transport.child),
            stderr_tail,
            session_id: Mutex::new(String::new()),
            effective_mode: Mutex::new(opts.permission_mode.clone()),
            turn_errors: Mutex::default(),
            guardian_events: Mutex::default(),
        });

        let reader_shared = shared.clone();
        let reader_task = tokio::spawn(async move {
            reader_loop(transport.stdout, reader_shared).await;
        });

        let session = Self {
            shared,
            opts,
            reader_task: Mutex::new(Some(reader_task)),
        };

        if let Err(e) = session.handshake().await {
            session.kill().await;
            return Err(e);
        }
        Ok((session, rx))
    }

    /// Lightweight auth probe: runs `initialize` → `initialized` → `account/read` and closes.
    pub async fn probe_auth(transport: Transport, client_name: &str) -> Result<AuthStatus> {
        let (tx, _rx) = mpsc::unbounded_channel();
        let stderr_tail = Arc::new(Mutex::new(VecDeque::with_capacity(STDERR_TAIL)));
        if let Some(stderr) = transport.stderr {
            spawn_stderr_reader(stderr, stderr_tail.clone(), None);
        }
        let shared = Arc::new(Shared {
            writer: tokio::sync::Mutex::new(Some(transport.stdin)),
            next_id: AtomicU64::new(1),
            pending_rpc: Mutex::default(),
            pending_approvals: Mutex::default(),
            stream: Mutex::default(),
            events: tx,
            tap: None,
            child: tokio::sync::Mutex::new(transport.child),
            stderr_tail,
            session_id: Mutex::new(String::new()),
            effective_mode: Mutex::new("default".into()),
            turn_errors: Mutex::default(),
            guardian_events: Mutex::default(),
        });
        let reader_shared = shared.clone();
        let reader_task = tokio::spawn(async move {
            reader_loop(transport.stdout, reader_shared).await;
        });

        let init = rpc_call(
            &shared,
            "initialize",
            json!({
                "clientInfo": {
                    "name": client_name,
                    "version": env!("CARGO_PKG_VERSION"),
                }
            }),
            STARTUP_TIMEOUT,
        )
        .await;
        let result = match init {
            Ok(_) => {
                let _ = write_frame(&shared, &wire::notification("initialized", json!({}))).await;
                rpc_call(
                    &shared,
                    "account/read",
                    json!({ "refreshToken": false }),
                    STARTUP_TIMEOUT,
                )
                .await
            }
            Err(e) => Err(e),
        };

        // Shut down the probe process cleanly.
        {
            let mut w = shared.writer.lock().await;
            *w = None;
        }
        if let Some(mut c) = shared.child.lock().await.take() {
            let _ = c.kill().await;
        }
        reader_task.abort();

        let val = result?;
        Ok(parse_auth_status(&val))
    }

    async fn handshake(&self) -> Result<()> {
        let init_res = rpc_call(
            &self.shared,
            "initialize",
            json!({
                "clientInfo": {
                    "name": self.opts.client_name,
                    "version": env!("CARGO_PKG_VERSION"),
                }
            }),
            STARTUP_TIMEOUT,
        )
        .await?;
        write_frame(&self.shared, &wire::notification("initialized", json!({}))).await?;

        let (approval_policy, sandbox, approvals_reviewer) =
            policy_for_mode(&self.opts.permission_mode);
        let model = (!self.opts.model.is_empty() && self.opts.model != "default")
            .then_some(self.opts.model.as_str());
        let config = codex_config_overrides(&self.opts.mcp_servers, &self.opts.add_dirs);

        let build_params = |policy: &str, sb: &str, reviewer: &str| {
            let mut base = Map::new();
            base.insert(
                "cwd".into(),
                Value::String(self.opts.cwd.to_string_lossy().into_owned()),
            );
            base.insert("approvalPolicy".into(), json!(policy));
            base.insert("approvalsReviewer".into(), json!(reviewer));
            base.insert("sandbox".into(), json!(sb));
            if let Some(m) = model {
                base.insert("model".into(), json!(m));
            }
            if let Some(c) = config.clone() {
                base.insert("config".into(), c);
            }
            base
        };

        let base = build_params(approval_policy, sandbox, approvals_reviewer);
        let mut fallback_reason: Option<String> = None;

        let start_fresh = |params: Map<String, Value>| {
            let shared = self.shared.clone();
            async move {
                rpc_call(
                    &shared,
                    "thread/start",
                    Value::Object(params),
                    STARTUP_TIMEOUT,
                )
                .await
            }
        };

        let thread_res = if let Some(resume_id) = &self.opts.resume_session_id {
            let mut resume_params = base.clone();
            resume_params.insert("threadId".into(), json!(resume_id));
            match rpc_call(
                &self.shared,
                "thread/resume",
                Value::Object(resume_params),
                STARTUP_TIMEOUT,
            )
            .await
            {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!(
                        session_id = %resume_id,
                        error = %e,
                        "codex thread/resume failed; falling back to thread/start"
                    );
                    match start_fresh(base).await {
                        Ok(v) => v,
                        Err(e) if self.opts.permission_mode == "auto" => {
                            let (fp, fs, fr) = policy_for_mode("default");
                            let v = start_fresh(build_params(fp, fs, fr)).await?;
                            *self.shared.effective_mode.lock().unwrap() = "default".into();
                            fallback_reason = Some(format!(
                                "Codex refused native auto_review ({e}); fell back to conservative default mode"
                            ));
                            v
                        }
                        Err(e) => return Err(e),
                    }
                }
            }
        } else {
            match start_fresh(base).await {
                Ok(v) => v,
                Err(e) if self.opts.permission_mode == "auto" => {
                    let (fp, fs, fr) = policy_for_mode("default");
                    let v = start_fresh(build_params(fp, fs, fr)).await?;
                    *self.shared.effective_mode.lock().unwrap() = "default".into();
                    fallback_reason = Some(format!(
                        "Codex refused native auto_review ({e}); fell back to conservative default mode"
                    ));
                    v
                }
                Err(e) => return Err(e),
            }
        };

        if self.opts.permission_mode == "auto" && fallback_reason.is_none() {
            match thread_res.get("approvalsReviewer").and_then(Value::as_str) {
                Some("auto_review" | "guardian_subagent") => {}
                Some(actual) => {
                    *self.shared.effective_mode.lock().unwrap() = "default".into();
                    fallback_reason = Some(format!(
                        "Codex session used approvalsReviewer={actual:?} instead of auto_review; fell back to conservative default mode"
                    ));
                }
                None => {
                    *self.shared.effective_mode.lock().unwrap() = "default".into();
                    fallback_reason = Some(
                        "Codex session omitted approvalsReviewer confirmation; fell back to conservative default mode"
                            .into(),
                    );
                }
            }
        }

        let thread_id = thread_res["thread"]["id"]
            .as_str()
            .ok_or_else(|| Error::Refused("codex thread/start returned no thread.id".into()))?
            .to_owned();
        *self.shared.session_id.lock().unwrap() = thread_id.clone();

        let effective_model = thread_res["model"]
            .as_str()
            .map(str::to_owned)
            .or_else(|| model.map(str::to_owned));
        let version = init_res["userAgent"].as_str().map(str::to_owned);

        let _ = self.shared.events.send(Event::Init {
            session_id: thread_id,
            model: effective_model,
            cwd: Some(self.opts.cwd.to_string_lossy().into_owned()),
            version,
            capabilities: vec!["codex-app-server".into()],
        });
        if let Some(reason) = fallback_reason {
            let _ = self.shared.events.send(Event::ModeFallback {
                requested: "auto".into(),
                effective: "default".into(),
                reason,
            });
        }
        Ok(())
    }

    pub fn session_id(&self) -> String {
        self.shared.session_id.lock().unwrap().clone()
    }
}

impl AgentSession for CodexSession {
    fn send<'a>(&'a self, text: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let thread_id = self.shared.session_id.lock().unwrap().clone();
            if thread_id.is_empty() {
                return Err(Error::Closed);
            }
            let effective_mode = self.shared.effective_mode.lock().unwrap().clone();
            let (approval_policy, _, approvals_reviewer) = policy_for_mode(&effective_mode);
            let mut params = Map::new();
            params.insert("threadId".into(), json!(thread_id));
            params.insert(
                "input".into(),
                json!([{
                    "type": "text",
                    "text": text,
                }]),
            );
            params.insert("approvalPolicy".into(), json!(approval_policy));
            params.insert("approvalsReviewer".into(), json!(approvals_reviewer));
            if self.opts.externally_confined && effective_mode != "bypassPermissions" {
                let net = if effective_mode == "plan" {
                    "restricted"
                } else {
                    "enabled"
                };
                params.insert(
                    "sandboxPolicy".into(),
                    json!({
                        "type": "externalSandbox",
                        "networkAccess": net,
                    }),
                );
            }
            params.insert(
                "cwd".into(),
                Value::String(self.opts.cwd.to_string_lossy().into_owned()),
            );
            if !self.opts.model.is_empty() && self.opts.model != "default" {
                params.insert("model".into(), json!(self.opts.model));
            }

            {
                let mut s = self.shared.stream.lock().unwrap();
                s.begin_turn(None);
            }
            self.shared.turn_errors.lock().unwrap().clear();

            let res = rpc_call(
                &self.shared,
                "turn/start",
                Value::Object(params),
                STARTUP_TIMEOUT,
            )
            .await?;

            if let Some(turn_id) = res["turn"]["id"].as_str() {
                let mut s = self.shared.stream.lock().unwrap();
                if s.active_turn_id.is_none() {
                    s.active_turn_id = Some(turn_id.to_owned());
                }
            }
            Ok(())
        })
    }

    fn interrupt(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let thread_id = self.shared.session_id.lock().unwrap().clone();
            let turn_id = self.shared.stream.lock().unwrap().active_turn_id.clone();
            let Some(turn_id) = turn_id else {
                return Ok(());
            };
            let _ = rpc_call(
                &self.shared,
                "turn/interrupt",
                json!({
                    "threadId": thread_id,
                    "turnId": turn_id,
                }),
                Duration::from_secs(10),
            )
            .await?;
            Ok(())
        })
    }

    fn respond<'a>(&'a self, request_id: &'a str, decision: Decision) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let pending = self
                .shared
                .pending_approvals
                .lock()
                .unwrap()
                .remove(request_id)
                .ok_or_else(|| Error::UnknownRequest(request_id.to_owned()))?;

            if let Decision::Deny { ref message, .. } = decision {
                self.shared.stream.lock().unwrap().denials.push(json!({
                    "tool": pending.tool_name,
                    "input": pending.input,
                    "reason": message,
                }));
            }

            let reply = build_approval_reply(&pending.kind, decision);
            write_frame(&self.shared, &wire::response_ok(pending.rpc_id, reply)).await
        })
    }

    fn approve_guardian_denied_action<'a>(&'a self, event: Value) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let thread_id = self.shared.session_id.lock().unwrap().clone();
            if thread_id.is_empty() {
                return Err(Error::Closed);
            }
            let _ = rpc_call(
                &self.shared,
                "thread/approveGuardianDeniedAction",
                json!({
                    "threadId": thread_id,
                    "event": event,
                }),
                STARTUP_TIMEOUT,
            )
            .await?;
            Ok(())
        })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            {
                let mut w = self.shared.writer.lock().await;
                *w = None;
            }
            let handle = self.reader_task.lock().unwrap().take();
            if let Some(h) = handle {
                let _ = tokio::time::timeout(EXIT_GRACE, h).await;
            }
            if let Some(mut child) = self.shared.child.lock().await.take() {
                let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
                let _ = child.kill().await;
            }
        })
    }

    fn kill(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            {
                let mut w = self.shared.writer.lock().await;
                *w = None;
            }
            if let Some(mut child) = self.shared.child.lock().await.take() {
                let _ = child.kill().await;
            }
            if let Some(h) = self.reader_task.lock().unwrap().take() {
                h.abort();
            }
        })
    }
}

fn parse_auth_status(val: &Value) -> AuthStatus {
    let account = val.get("account").filter(|v| !v.is_null());
    match account {
        Some(acc) => {
            let email = acc.get("email").and_then(Value::as_str).map(str::to_owned);
            AuthStatus {
                signed_in: true,
                email,
            }
        }
        None => {
            let requires = val
                .get("requiresOpenaiAuth")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            AuthStatus {
                signed_in: !requires,
                email: None,
            }
        }
    }
}

fn build_approval_reply(kind: &ApprovalKind, decision: Decision) -> Value {
    match kind {
        ApprovalKind::CommandExecution | ApprovalKind::FileChange => match decision {
            Decision::Allow { .. } => json!({ "decision": "accept" }),
            Decision::Deny {
                interrupt: true, ..
            } => json!({ "decision": "cancel" }),
            Decision::Deny {
                interrupt: false, ..
            } => json!({ "decision": "decline" }),
        },
        ApprovalKind::Permissions {
            requested_permissions,
        } => match decision {
            Decision::Allow { .. } => json!({
                "permissions": requested_permissions,
                "scope": "turn",
            }),
            Decision::Deny { .. } => json!({
                "permissions": {},
            }),
        },
        ApprovalKind::UserInput => match decision {
            Decision::Allow { updated_input } => {
                let mut out = Map::new();
                if let Some(answers) = updated_input
                    .as_ref()
                    .and_then(|v| v.get("answers"))
                    .and_then(Value::as_object)
                {
                    for (k, v) in answers {
                        let list = match v {
                            Value::Array(arr) => arr.clone(),
                            Value::String(s) => vec![Value::String(s.clone())],
                            other => vec![Value::String(other.to_string())],
                        };
                        out.insert(k.clone(), json!({ "answers": list }));
                    }
                }
                json!({ "answers": out })
            }
            Decision::Deny { .. } => json!({ "answers": {} }),
        },
    }
}

async fn write_frame(shared: &Shared, value: &Value) -> Result<()> {
    let line = serde_json::to_string(value).expect("json-rpc serializes");
    if let Some(tap) = &shared.tap {
        tap(Dir::Send, &line);
    }
    let mut guard = shared.writer.lock().await;
    let writer = guard.as_mut().ok_or(Error::Closed)?;
    writer.write_all(line.as_bytes()).await?;
    writer.write_all(b"\n").await?;
    writer.flush().await?;
    Ok(())
}

async fn rpc_call(
    shared: &Shared,
    method: &str,
    params: Value,
    timeout: Duration,
) -> Result<Value> {
    let id = shared.next_id.fetch_add(1, Ordering::Relaxed);
    let (tx, rx) = oneshot::channel();
    shared.pending_rpc.lock().unwrap().insert(id, tx);
    if let Err(e) = write_frame(shared, &wire::request(id, method, params)).await {
        shared.pending_rpc.lock().unwrap().remove(&id);
        return Err(e);
    }
    match tokio::time::timeout(timeout, rx).await {
        Ok(Ok(res)) => res,
        Ok(Err(_)) => Err(Error::Closed),
        Err(_) => {
            shared.pending_rpc.lock().unwrap().remove(&id);
            Err(Error::Timeout)
        }
    }
}

fn spawn_stderr_reader(
    stderr: Box<dyn AsyncRead + Send + Unpin>,
    tail: Arc<Mutex<VecDeque<String>>>,
    tap: Option<Tap>,
) {
    tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if let Some(t) = &tap {
                t(Dir::Stderr, &line);
            }
            let mut q = tail.lock().unwrap();
            if q.len() >= STDERR_TAIL {
                q.pop_front();
            }
            q.push_back(line);
        }
    });
}

async fn reader_loop(stdout: Box<dyn AsyncRead + Send + Unpin>, shared: Arc<Shared>) {
    let mut lines = BufReader::new(stdout).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(tap) = &shared.tap {
            tap(Dir::Recv, trimmed);
        }
        let Some(msg) = wire::parse_line(trimmed) else {
            tracing::debug!(line = %trimmed, "ignoring unparseable codex line");
            continue;
        };
        match msg {
            Incoming::Response { id, result, error } => {
                if let Some(tx) = shared.pending_rpc.lock().unwrap().remove(&id) {
                    let res = match error {
                        Some(RpcError { code, message }) => {
                            Err(Error::Refused(format!("Codex RPC error {code}: {message}")))
                        }
                        None => Ok(result.unwrap_or(Value::Null)),
                    };
                    let _ = tx.send(res);
                }
            }
            Incoming::Request { id, method, params } => {
                handle_server_request(&shared, id, &method, params).await;
            }
            Incoming::Notification { method, params } => {
                handle_notification(&shared, &method, params);
            }
        }
    }

    // Fail any pending RPC calls.
    let pending: Vec<_> = shared
        .pending_rpc
        .lock()
        .unwrap()
        .drain()
        .map(|(_, tx)| tx)
        .collect();
    for tx in pending {
        let _ = tx.send(Err(Error::Closed));
    }

    // Withdraw any unanswered approval requests so the UI clears them immediately.
    let withdrawn: Vec<String> = shared
        .pending_approvals
        .lock()
        .unwrap()
        .drain()
        .map(|(k, _)| k)
        .collect();
    for id in withdrawn {
        let _ = shared.events.send(Event::PermissionWithdrawn { id });
    }

    // If the process died mid-turn, abort open blocks and emit a Failed TurnEnded before Exited.
    let crashed_turn = {
        let mut s = shared.stream.lock().unwrap();
        let active = s.active_turn_id.take();
        s.flush_all(&shared.events, true);
        if active.is_some() {
            Some((s.last_text.take(), std::mem::take(&mut s.denials)))
        } else {
            None
        }
    };
    if let Some((partial, denials)) = crashed_turn {
        let session_id = shared.session_id.lock().unwrap().clone();
        let mut errors = std::mem::take(&mut *shared.turn_errors.lock().unwrap());
        errors.push("codex process exited mid-turn".into());
        let _ = shared.events.send(Event::TurnEnded(TurnEnd {
            session_id,
            outcome: Outcome::Failed,
            result: partial,
            errors,
            cost_usd: None,
            duration_ms: None,
            num_turns: None,
            denials,
        }));
    }

    let code = if let Some(mut c) = shared.child.lock().await.take() {
        c.wait().await.ok().and_then(|s| s.code())
    } else {
        None
    };
    let stderr_tail: Vec<String> = shared.stderr_tail.lock().unwrap().iter().cloned().collect();
    let _ = shared.events.send(Event::Exited { code, stderr_tail });
}

async fn handle_server_request(shared: &Arc<Shared>, rpc_id: Value, method: &str, params: Value) {
    let req_id = match &rpc_id {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    };

    let parsed = match method {
        "item/commandExecution/requestApproval" => {
            let command = params["command"].as_str().unwrap_or("").to_owned();
            let cwd = params["cwd"].as_str().map(str::to_owned);
            let reason = params["reason"].as_str().map(str::to_owned);
            let tool_use_id = params["itemId"].as_str().map(str::to_owned);
            let input = json!({
                "command": command,
                "cwd": cwd,
                "reason": reason,
            });
            let description = reason.or_else(|| (!command.is_empty()).then_some(command));
            Some((
                ApprovalKind::CommandExecution,
                "Bash".to_owned(),
                tool_use_id,
                input,
                description,
                params
                    .get("proposedExecpolicyAmendment")
                    .cloned()
                    .unwrap_or(Value::Null),
            ))
        }
        "item/fileChange/requestApproval" => {
            let grant_root = params["grantRoot"].as_str().map(str::to_owned);
            let reason = params["reason"].as_str().map(str::to_owned);
            let tool_use_id = params["itemId"].as_str().map(str::to_owned);
            let input = json!({
                "grantRoot": grant_root,
                "reason": reason,
            });
            let description = reason.or(grant_root);
            Some((
                ApprovalKind::FileChange,
                "Edit".to_owned(),
                tool_use_id,
                input,
                description,
                Value::Null,
            ))
        }
        "item/permissions/requestApproval" => {
            let permissions = params["permissions"].clone();
            let reason = params["reason"].as_str().map(str::to_owned);
            let tool_use_id = params["itemId"].as_str().map(str::to_owned);
            let input = json!({
                "permissions": permissions,
                "cwd": params["cwd"],
                "reason": reason,
            });
            Some((
                ApprovalKind::Permissions {
                    requested_permissions: permissions,
                },
                "Permissions".to_owned(),
                tool_use_id,
                input,
                reason,
                Value::Null,
            ))
        }
        "item/tool/requestUserInput" => {
            let tool_use_id = params["itemId"].as_str().map(str::to_owned);
            let questions = params.get("questions").cloned().unwrap_or(json!([]));
            let input = json!({ "questions": questions });
            Some((
                ApprovalKind::UserInput,
                "AskUserQuestion".to_owned(),
                tool_use_id,
                input,
                Some("Codex requested user input".into()),
                Value::Null,
            ))
        }
        other => {
            tracing::warn!(method = %other, "refusing unsupported codex server request");
            let _ = write_frame(
                shared,
                &wire::response_err(
                    rpc_id,
                    -32601,
                    &format!("unsupported client method: {other}"),
                ),
            )
            .await;
            return;
        }
    };

    if let Some((kind, tool_name, tool_use_id, input, description, suggestions)) = parsed {
        shared.pending_approvals.lock().unwrap().insert(
            req_id.clone(),
            PendingApproval {
                rpc_id,
                kind,
                tool_name: tool_name.clone(),
                input: input.clone(),
            },
        );
        let _ = shared
            .events
            .send(Event::PermissionRequest(PermissionRequest {
                id: req_id,
                tool_name,
                tool_use_id,
                input,
                description,
                suggestions,
            }));
    }
}

fn handle_notification(shared: &Shared, method: &str, params: Value) {
    match method {
        "turn/started" => {
            if let Some(turn_id) = params["turn"]["id"].as_str() {
                let mut s = shared.stream.lock().unwrap();
                s.active_turn_id = Some(turn_id.to_owned());
            }
        }
        "item/agentMessage/delta" => {
            let item_id = params["itemId"].as_str().unwrap_or("agent_msg");
            let delta = params["delta"].as_str().unwrap_or("");
            let mut s = shared.stream.lock().unwrap();
            s.push_delta(&shared.events, item_id, TextKind::Text, delta);
        }
        "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => {
            let item_id = params["itemId"].as_str().unwrap_or("reasoning");
            let delta = params["delta"].as_str().unwrap_or("");
            let mut s = shared.stream.lock().unwrap();
            s.push_delta(&shared.events, item_id, TextKind::Thinking, delta);
        }
        "item/commandExecution/outputDelta" => {
            if let (Some(item_id), Some(delta)) =
                (params["itemId"].as_str(), params["delta"].as_str())
            {
                shared
                    .stream
                    .lock()
                    .unwrap()
                    .append_tool_output(item_id, delta);
            }
        }
        "item/started" => {
            let item = &params["item"];
            let item_id = item["id"].as_str().unwrap_or("item");
            let kind = item["type"].as_str().unwrap_or("");
            let mut s = shared.stream.lock().unwrap();
            match kind {
                "commandExecution" => {
                    s.start_tool(
                        &shared.events,
                        item_id,
                        "Bash".into(),
                        json!({
                            "command": item["command"],
                            "cwd": item["cwd"],
                        }),
                    );
                }
                "fileChange" => {
                    s.start_tool(
                        &shared.events,
                        item_id,
                        "Edit".into(),
                        json!({ "changes": item["changes"] }),
                    );
                }
                "mcpToolCall" => {
                    let server = item["server"].as_str().unwrap_or("mcp");
                    let tool = item["tool"].as_str().unwrap_or("call");
                    s.start_tool(
                        &shared.events,
                        item_id,
                        format!("mcp__{server}__{tool}"),
                        item["arguments"].clone(),
                    );
                }
                "dynamicToolCall" => {
                    let tool = item["tool"].as_str().unwrap_or("tool");
                    s.start_tool(
                        &shared.events,
                        item_id,
                        tool.to_owned(),
                        item["arguments"].clone(),
                    );
                }
                "webSearch" => {
                    s.start_tool(
                        &shared.events,
                        item_id,
                        "WebSearch".into(),
                        json!({ "query": item["query"] }),
                    );
                }
                _ => {}
            }
        }
        "item/completed" => {
            let item = &params["item"];
            let item_id = item["id"].as_str().unwrap_or("item");
            let kind = item["type"].as_str().unwrap_or("");
            let mut s = shared.stream.lock().unwrap();
            match kind {
                "agentMessage" => {
                    let text = item["text"].as_str();
                    s.finish_text(&shared.events, item_id, TextKind::Text, text);
                }
                "reasoning" => {
                    let joined = extract_reasoning_text(item);
                    s.finish_text(
                        &shared.events,
                        item_id,
                        TextKind::Thinking,
                        joined.as_deref(),
                    );
                }
                "commandExecution" => {
                    let exit_code = item["exitCode"].as_i64();
                    let status = item["status"].as_str().unwrap_or("");
                    let is_error = status == "failed"
                        || status == "declined"
                        || exit_code.is_some_and(|c| c != 0);
                    let output = item
                        .get("aggregatedOutput")
                        .cloned()
                        .filter(|v| !v.is_null())
                        .unwrap_or_else(|| json!({ "status": status, "exitCode": exit_code }));
                    s.finish_tool(
                        &shared.events,
                        item_id,
                        "Bash".into(),
                        json!({
                            "command": item["command"],
                            "cwd": item["cwd"],
                        }),
                        output,
                        is_error,
                    );
                }
                "fileChange" => {
                    let status = item["status"].as_str().unwrap_or("");
                    let is_error = status == "failed" || status == "declined";
                    s.finish_tool(
                        &shared.events,
                        item_id,
                        "Edit".into(),
                        json!({ "changes": item["changes"] }),
                        json!({ "status": status, "changes": item["changes"] }),
                        is_error,
                    );
                }
                "mcpToolCall" => {
                    let server = item["server"].as_str().unwrap_or("mcp");
                    let tool = item["tool"].as_str().unwrap_or("call");
                    let status = item["status"].as_str().unwrap_or("");
                    let is_error = status == "failed" || !item["error"].is_null();
                    let output = if is_error && !item["error"].is_null() {
                        item["error"].clone()
                    } else {
                        item["result"].clone()
                    };
                    s.finish_tool(
                        &shared.events,
                        item_id,
                        format!("mcp__{server}__{tool}"),
                        item["arguments"].clone(),
                        output,
                        is_error,
                    );
                }
                "dynamicToolCall" => {
                    let tool = item["tool"].as_str().unwrap_or("tool");
                    let is_error = item["success"].as_bool() == Some(false)
                        || item["status"].as_str() == Some("failed");
                    s.finish_tool(
                        &shared.events,
                        item_id,
                        tool.to_owned(),
                        item["arguments"].clone(),
                        item["contentItems"].clone(),
                        is_error,
                    );
                }
                "webSearch" => {
                    s.finish_tool(
                        &shared.events,
                        item_id,
                        "WebSearch".into(),
                        json!({ "query": item["query"] }),
                        item["results"].clone(),
                        false,
                    );
                }
                _ => {}
            }
        }
        "codex/event/guardian_assessment" => {
            if let Some(msg) = params.get("msg")
                && let Some(id) = msg.get("id").and_then(Value::as_str)
            {
                shared
                    .guardian_events
                    .lock()
                    .unwrap()
                    .insert(id.to_owned(), msg.clone());
            }
        }
        "item/autoApprovalReview/started" => {
            let review_id = params["reviewId"].as_str().unwrap_or("");
            tracing::debug!(review_id = %review_id, "codex auto_review started");
        }
        "item/autoApprovalReview/completed" => {
            let review_id = params["reviewId"].as_str().unwrap_or("review");
            let review = &params["review"];
            let status = review["status"].as_str().unwrap_or("unknown");
            let risk_level = review["riskLevel"].as_str();
            let user_authorization = review["userAuthorization"].as_str();
            let rationale = review["rationale"].as_str();
            let action = params.get("action").cloned().unwrap_or(Value::Null);
            let is_error = status != "approved";
            let summary = match risk_level {
                Some(risk) => format!("{status} (risk: {risk})"),
                None => status.to_owned(),
            };
            let tool_id = format!("auto_review_{review_id}");
            let mut input_obj = Map::new();
            input_obj.insert("summary".into(), json!(summary));
            input_obj.insert("status".into(), json!(status));
            input_obj.insert("riskLevel".into(), json!(risk_level));
            input_obj.insert("action".into(), action.clone());
            if status == "denied" {
                let guardian_event = shared
                    .guardian_events
                    .lock()
                    .unwrap()
                    .remove(review_id)
                    .unwrap_or_else(|| {
                        json!({
                            "id": review_id,
                            "target_item_id": params.get("targetItemId").cloned().unwrap_or(Value::Null),
                            "turn_id": params["turnId"].as_str().unwrap_or(""),
                            "status": status,
                            "risk_level": risk_level,
                            "user_authorization": user_authorization,
                            "rationale": rationale,
                            "decision_source": params.get("decisionSource").cloned().unwrap_or(Value::Null),
                            "action": action,
                        })
                    });
                input_obj.insert("guardianEvent".into(), guardian_event);
            }
            let input = Value::Object(input_obj);
            let output = json!({
                "status": status,
                "riskLevel": risk_level,
                "rationale": rationale,
            });
            let mut s = shared.stream.lock().unwrap();
            s.finish_tool(
                &shared.events,
                &tool_id,
                "AutoReview".into(),
                input,
                output,
                is_error,
            );
            if is_error {
                s.denials.push(json!({
                    "reviewer": "auto_review",
                    "reviewId": review_id,
                    "status": status,
                    "riskLevel": risk_level,
                    "rationale": rationale,
                    "action": action,
                }));
            }
        }
        "guardianWarning" => {
            let message = params["message"].as_str().unwrap_or("Guardian warning");
            let mut s = shared.stream.lock().unwrap();
            let tool_id = format!("guardian_warning_{}", s.next_block);
            s.finish_tool(
                &shared.events,
                &tool_id,
                "AutoReview".into(),
                json!({ "summary": "Guardian warning" }),
                Value::String(message.to_owned()),
                true,
            );
        }
        "autoApprovalReview/strictReviewRequired" => {
            let mut s = shared.stream.lock().unwrap();
            let tool_id = format!("strict_review_{}", s.next_block);
            s.finish_tool(
                &shared.events,
                &tool_id,
                "AutoReview".into(),
                json!({ "summary": "Strict review required" }),
                params,
                true,
            );
        }
        "error" => {
            let will_retry = params["willRetry"].as_bool().unwrap_or(false);
            if !will_retry && let Some(msg) = params["error"]["message"].as_str() {
                shared.turn_errors.lock().unwrap().push(msg.to_owned());
            }
        }
        "turn/completed" => {
            let turn = &params["turn"];
            let status = turn["status"].as_str().unwrap_or("completed");
            let outcome = match status {
                "completed" => Outcome::Completed,
                "interrupted" => Outcome::Interrupted,
                _ => Outcome::Failed,
            };
            let aborted = outcome != Outcome::Completed;
            let (result, denials) = {
                let mut s = shared.stream.lock().unwrap();
                s.active_turn_id = None;
                s.flush_all(&shared.events, aborted);
                (s.last_text.take(), std::mem::take(&mut s.denials))
            };
            // Withdraw any approval requests that were left open when a turn was interrupted/failed.
            if aborted {
                let leftover: Vec<String> = shared
                    .pending_approvals
                    .lock()
                    .unwrap()
                    .drain()
                    .map(|(k, _)| k)
                    .collect();
                for id in leftover {
                    let _ = shared.events.send(Event::PermissionWithdrawn { id });
                }
            }
            let mut errors = std::mem::take(&mut *shared.turn_errors.lock().unwrap());
            if let Some(err_msg) = turn["error"]["message"].as_str()
                && !errors.iter().any(|e| e == err_msg)
            {
                errors.push(err_msg.to_owned());
            }
            let duration_ms = turn["durationMs"].as_u64();
            let session_id = shared.session_id.lock().unwrap().clone();
            let _ = shared.events.send(Event::TurnEnded(TurnEnd {
                session_id,
                outcome,
                result,
                errors,
                cost_usd: None,
                duration_ms,
                num_turns: None,
                denials,
            }));
        }
        _ => {}
    }
}

fn extract_reasoning_text(item: &Value) -> Option<String> {
    let mut parts = Vec::new();
    for field in ["summary", "content"] {
        if let Some(arr) = item.get(field).and_then(Value::as_array) {
            for entry in arr {
                if let Some(s) = entry.as_str() {
                    if !s.is_empty() {
                        parts.push(s.to_owned());
                    }
                } else if let Some(s) = entry.get("text").and_then(Value::as_str)
                    && !s.is_empty()
                {
                    parts.push(s.to_owned());
                }
            }
        }
    }
    (!parts.is_empty()).then(|| parts.join("\n"))
}
