//! One live `claude` process: a reader task that routes every line, and methods to drive it.
//!
//! The reader never waits on the owner. Control responses go to whoever is awaiting them,
//! control requests the adapter can answer alone (hooks, MCP) are answered at once, and
//! permission requests become events that the owner answers with [`Session::respond`].

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub use nc_agent::{Decision, Dir, Error, Result, Tap, Transport};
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
        Self::start_for_mode(t, "default", "", tap).await
    }

    /// Like [`Session::start`], and when `requested_mode == "auto"` verifies that Claude's
    /// `initialize` reply actually activated native Auto mode for `requested_model`. If Auto
    /// is unavailable, switches conservatively to `"default"` and emits [`Event::ModeFallback`].
    pub async fn start_for_mode(
        t: Transport,
        requested_mode: &str,
        requested_model: &str,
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
        let fallback_tx = tx.clone();
        let reader = tokio::spawn(read_loop(inner.clone(), t.stdout, t.child, tail, tx));
        let session = Session {
            inner,
            reader: Mutex::new(Some(reader)),
        };
        let init = session
            .request(json!({ "subtype": "initialize", "hooks": {} }))
            .await?;

        if requested_mode == "auto"
            && let Some(reason) = claude_auto_unavailable(&init, requested_model)
        {
            if init.get("current_permission_mode").and_then(Value::as_str) != Some("default") {
                session.set_permission_mode("default").await?;
            }
            let _ = fallback_tx.send(Event::ModeFallback {
                requested: "auto".into(),
                effective: "default".into(),
                reason,
            });
        }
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

    /// Kill the process immediately by closing stdin and aborting the reader task.
    pub async fn kill(&self) {
        drop(self.inner.stdin.lock().await.take());
        if let Some(reader) = self.reader.lock().unwrap().take() {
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

impl nc_agent::AgentSession for Session {
    fn send<'a>(&'a self, text: &'a str) -> nc_agent::BoxFuture<'a, Result<()>> {
        Box::pin(self.send(text))
    }

    fn interrupt(&self) -> nc_agent::BoxFuture<'_, Result<()>> {
        Box::pin(self.interrupt())
    }

    fn respond<'a>(
        &'a self,
        request_id: &'a str,
        decision: Decision,
    ) -> nc_agent::BoxFuture<'a, Result<()>> {
        Box::pin(self.respond(request_id, decision))
    }

    fn close(&self) -> nc_agent::BoxFuture<'_, ()> {
        Box::pin(self.close())
    }

    fn kill(&self) -> nc_agent::BoxFuture<'_, ()> {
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

/// Returns a human-readable fallback reason when the caller requested native `"auto"` mode
/// but Claude's `initialize` response does not positively confirm Auto is active and supported
/// by the requested model. Missing metadata fails closed to conservative `"default"` mode.
fn claude_auto_unavailable(init: &Value, requested_model: &str) -> Option<String> {
    match init.get("current_permission_mode").and_then(Value::as_str) {
        Some("auto") => {}
        Some(actual) => {
            return Some(format!(
                "Claude Code started in {actual:?} instead of native auto mode; fell back to conservative default mode"
            ));
        }
        None => {
            return Some(
                "Claude Code initialize response omitted current_permission_mode; fell back to conservative default mode"
                    .into(),
            );
        }
    }
    let Some(models) = init.get("models").and_then(Value::as_array) else {
        return Some(
            "Claude Code initialize response omitted model capability metadata; fell back to conservative default mode"
                .into(),
        );
    };
    let target = if requested_model.is_empty() {
        "default"
    } else {
        requested_model
    };
    let Some(model) = models.iter().find(|m| {
        m.get("value").and_then(Value::as_str) == Some(target)
            || m.get("resolvedModel").and_then(Value::as_str) == Some(target)
    }) else {
        return Some(format!(
            "Claude model {target:?} was not present in initialize capabilities; fell back to conservative default mode"
        ));
    };
    if model.get("supportsAutoMode").and_then(Value::as_bool) != Some(true) {
        return Some(format!(
            "Claude model {target:?} does not confirm supportsAutoMode; fell back to conservative default mode"
        ));
    }
    None
}

#[cfg(test)]
mod auto_mode_tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    fn fake_transport() -> (
        Transport,
        BufReader<tokio::io::DuplexStream>,
        tokio::io::DuplexStream,
    ) {
        let (client_in, peer_out) = tokio::io::duplex(64 * 1024);
        let (peer_in, client_out) = tokio::io::duplex(64 * 1024);
        let transport = Transport {
            stdin: Box::new(client_in),
            stdout: Box::new(client_out),
            stderr: None,
            child: None,
        };
        (transport, BufReader::new(peer_out), peer_in)
    }

    async fn read_json(r: &mut BufReader<tokio::io::DuplexStream>) -> Value {
        let mut line = String::new();
        r.read_line(&mut line).await.unwrap();
        serde_json::from_str(&line).unwrap()
    }

    async fn send_json(w: &mut tokio::io::DuplexStream, v: Value) {
        let mut s = serde_json::to_string(&v).unwrap();
        s.push('\n');
        w.write_all(s.as_bytes()).await.unwrap();
        w.flush().await.unwrap();
    }

    #[tokio::test]
    async fn auto_mode_active_when_confirmed_and_model_supports_it() {
        let (transport, mut peer_r, mut peer_w) = fake_transport();
        let peer = tokio::spawn(async move {
            let req = read_json(&mut peer_r).await;
            assert_eq!(req["request"]["subtype"], "initialize");
            send_json(
                &mut peer_w,
                json!({
                    "type": "control_response",
                    "response": {
                        "subtype": "success",
                        "request_id": req["request_id"],
                        "response": {
                            "current_permission_mode": "auto",
                            "models": [
                                { "value": "default", "supportsAutoMode": true },
                                { "value": "claude-haiku-4-5-20251001" }
                            ]
                        }
                    }
                }),
            )
            .await;
            drop(peer_w);
        });
        let (session, mut rx, _) = Session::start_for_mode(transport, "auto", "default", None)
            .await
            .unwrap();
        session.close().await;
        peer.await.unwrap();
        let mut saw_fallback = false;
        while let Some(ev) = rx.recv().await {
            if matches!(ev, Event::ModeFallback { .. }) {
                saw_fallback = true;
            }
        }
        assert!(!saw_fallback);
    }

    #[tokio::test]
    async fn auto_mode_falls_back_when_model_lacks_supports_auto_mode() {
        let (transport, mut peer_r, mut peer_w) = fake_transport();
        let peer = tokio::spawn(async move {
            let req = read_json(&mut peer_r).await;
            assert_eq!(req["request"]["subtype"], "initialize");
            send_json(
                &mut peer_w,
                json!({
                    "type": "control_response",
                    "response": {
                        "subtype": "success",
                        "request_id": req["request_id"],
                        "response": {
                            "current_permission_mode": "auto",
                            "models": [
                                { "value": "default", "supportsAutoMode": true },
                                { "value": "claude-haiku-4-5-20251001" }
                            ]
                        }
                    }
                }),
            )
            .await;
            // Expect explicit downgrade to conservative default mode.
            let set = read_json(&mut peer_r).await;
            assert_eq!(set["request"]["subtype"], "set_permission_mode");
            assert_eq!(set["request"]["mode"], "default");
            send_json(
                &mut peer_w,
                json!({
                    "type": "control_response",
                    "response": {
                        "subtype": "success",
                        "request_id": set["request_id"],
                        "response": {}
                    }
                }),
            )
            .await;
            drop(peer_w);
        });
        let (session, mut rx, _) =
            Session::start_for_mode(transport, "auto", "claude-haiku-4-5-20251001", None)
                .await
                .unwrap();
        session.close().await;
        peer.await.unwrap();
        let mut fallbacks = Vec::new();
        while let Some(ev) = rx.recv().await {
            if let Event::ModeFallback {
                requested,
                effective,
                reason,
            } = ev
            {
                fallbacks.push((requested, effective, reason));
            }
        }
        assert_eq!(fallbacks.len(), 1);
        assert_eq!(fallbacks[0].0, "auto");
        assert_eq!(fallbacks[0].1, "default");
        assert!(fallbacks[0].2.contains("claude-haiku-4-5-20251001"));
    }

    #[tokio::test]
    async fn auto_mode_falls_back_when_cli_starts_in_default() {
        let (transport, mut peer_r, mut peer_w) = fake_transport();
        let peer = tokio::spawn(async move {
            let req = read_json(&mut peer_r).await;
            send_json(
                &mut peer_w,
                json!({
                    "type": "control_response",
                    "response": {
                        "subtype": "success",
                        "request_id": req["request_id"],
                        "response": {
                            "current_permission_mode": "default",
                            "models": [{ "value": "default", "supportsAutoMode": true }]
                        }
                    }
                }),
            )
            .await;
            drop(peer_w);
        });
        let (session, mut rx, _) = Session::start_for_mode(transport, "auto", "default", None)
            .await
            .unwrap();
        session.close().await;
        peer.await.unwrap();
        let mut saw_fallback = false;
        while let Some(ev) = rx.recv().await {
            if let Event::ModeFallback {
                requested,
                effective,
                ..
            } = ev
            {
                assert_eq!(requested, "auto");
                assert_eq!(effective, "default");
                saw_fallback = true;
            }
        }
        assert!(saw_fallback);
    }

    #[tokio::test]
    async fn auto_mode_fails_closed_when_capability_metadata_is_omitted() {
        for (name, response) in [
            (
                "missing current_permission_mode",
                json!({ "models": [{ "value": "default", "supportsAutoMode": true }] }),
            ),
            (
                "missing models",
                json!({ "current_permission_mode": "auto" }),
            ),
        ] {
            let (transport, mut peer_r, mut peer_w) = fake_transport();
            let peer = tokio::spawn(async move {
                let req = read_json(&mut peer_r).await;
                send_json(
                    &mut peer_w,
                    json!({
                        "type": "control_response",
                        "response": {
                            "subtype": "success",
                            "request_id": req["request_id"],
                            "response": response,
                        }
                    }),
                )
                .await;
                let set = read_json(&mut peer_r).await;
                assert_eq!(set["request"]["subtype"], "set_permission_mode");
                assert_eq!(set["request"]["mode"], "default");
                send_json(
                    &mut peer_w,
                    json!({
                        "type": "control_response",
                        "response": {
                            "subtype": "success",
                            "request_id": set["request_id"],
                            "response": {}
                        }
                    }),
                )
                .await;
                drop(peer_w);
            });
            let (session, mut rx, _) = Session::start_for_mode(transport, "auto", "default", None)
                .await
                .unwrap();
            session.close().await;
            peer.await.unwrap();
            let mut saw_fallback = false;
            while let Some(ev) = rx.recv().await {
                if let Event::ModeFallback {
                    requested,
                    effective,
                    ..
                } = ev
                {
                    assert_eq!(requested, "auto");
                    assert_eq!(effective, "default");
                    saw_fallback = true;
                }
            }
            assert!(saw_fallback, "expected fail-closed fallback for {name}");
        }
    }
}
