//! Phase 0 spike: drive the `claude` CLI over its stream-json + control protocol from Rust.
//!
//! Usage: claude-stream <scratch-dir> <transcript-dir>
//! Runs phase 1 (initialize, allow, deny, interrupt, SDK MCP tool) in one process, then
//! phase 2 (resume by session id) in a second process.

use serde::Deserialize;
use serde_json::{json, Value};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::mpsc;

/// Typed view of the CLI's stdout. Unknown `type`s land in `Other` so drift never crashes.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Incoming {
    System {
        subtype: String,
        #[serde(default)]
        session_id: Option<String>,
        #[serde(default)]
        model: Option<String>,
    },
    StreamEvent {
        event: Value,
    },
    Assistant {
        message: ContentMessage,
    },
    User {
        message: Value,
    },
    Result {
        subtype: String,
        #[serde(default)]
        is_error: bool,
        #[serde(default)]
        result: Option<String>,
        session_id: String,
        #[serde(default)]
        num_turns: Option<u64>,
        #[serde(default)]
        total_cost_usd: Option<f64>,
    },
    ControlRequest {
        request_id: String,
        request: Value,
    },
    ControlResponse {
        response: ControlResponseBody,
    },
    ControlCancelRequest {
        request_id: String,
    },
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
struct ContentMessage {
    #[serde(default)]
    content: Vec<Value>,
}

#[derive(Debug, Deserialize)]
struct ControlResponseBody {
    subtype: String,
    request_id: String,
    #[serde(default)]
    response: Option<Value>,
    #[serde(default)]
    error: Option<String>,
}

// ---------- transcript ----------

struct Transcript {
    file: std::fs::File,
    replacements: Vec<(String, String)>,
}

const REDACT_KEYS: &[&str] = &[
    "email",
    "emailAddress",
    "account",
    "organization",
    "organizationName",
    "organizationUuid",
    "accountUuid",
    "userId",
    "user_id",
    "credential_expires_at",
];

/// The user's own agents, skills and commands (from ~/.claude): not secret, but personal and noisy.
const ELIDE_KEYS: &[&str] = &["agents", "commands", "skills", "slash_commands"];

impl Transcript {
    fn new(path: &Path, replacements: Vec<(String, String)>) -> Self {
        let file = std::fs::File::create(path).expect("create transcript");
        Self { file, replacements }
    }

    fn record(&mut self, dir: &str, line: &str) {
        let ts = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64;
        let msg = match serde_json::from_str::<Value>(line) {
            Ok(mut v) => {
                self.redact(&mut v);
                v
            }
            Err(_) => Value::String(self.scrub(line)),
        };
        let rec = json!({ "ts": ts, "dir": dir, "msg": msg });
        writeln!(self.file, "{rec}").unwrap();
    }

    fn redact(&self, v: &mut Value) {
        match v {
            Value::Object(map) => {
                for (k, val) in map.iter_mut() {
                    if REDACT_KEYS.contains(&k.as_str()) && !val.is_null() {
                        *val = Value::String("[redacted]".into());
                    } else if let (true, Some(n)) =
                        (ELIDE_KEYS.contains(&k.as_str()), val.as_array().map(Vec::len))
                    {
                        *val = Value::String(format!("[{n} items elided]"));
                    } else {
                        self.redact(val);
                    }
                }
            }
            Value::Array(a) => a.iter_mut().for_each(|x| self.redact(x)),
            Value::String(s) => *s = self.scrub(s),
            _ => {}
        }
    }

    fn scrub(&self, s: &str) -> String {
        let mut out = s.to_string();
        for (from, to) in &self.replacements {
            out = out.replace(from, to);
        }
        scrub_emails(&out)
    }
}

/// Replace anything shaped like local@domain.tld with [email].
fn scrub_emails(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let is_local = |c: char| c.is_ascii_alphanumeric() || "._%+-".contains(c);
    let is_domain = |c: char| c.is_ascii_alphanumeric() || ".-".contains(c);
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '@' && i > 0 && is_local(chars[i - 1]) {
            let mut start = i;
            while start > 0 && is_local(chars[start - 1]) {
                start -= 1;
            }
            let mut end = i + 1;
            while end < chars.len() && is_domain(chars[end]) {
                end += 1;
            }
            let domain: String = chars[i + 1..end].iter().collect();
            if domain.contains('.') && !domain.starts_with('.') && end > i + 1 {
                let keep = out.chars().count() - (i - start);
                out = out.chars().take(keep).collect();
                out.push_str("[email]");
                i = end;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

// ---------- session ----------

#[derive(Clone, Copy, PartialEq)]
enum Permission {
    Allow,
    Deny,
}

struct TurnOpts {
    permission: Permission,
    interrupt_on_first_delta: bool,
}

struct Session {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: mpsc::UnboundedReceiver<String>,
    log: Arc<Mutex<Transcript>>,
    next_id: u64,
    session_id: Option<String>,
}

impl Session {
    fn spawn(cwd: &Path, resume: Option<&str>, log: Transcript) -> Session {
        let mcp_config = json!({ "mcpServers": { "spike": { "type": "sdk", "name": "spike" } } });
        let mut cmd = Command::new("claude");
        cmd.args([
            "--output-format",
            "stream-json",
            "--verbose",
            "--input-format",
            "stream-json",
            "--model",
            "haiku",
            "--permission-prompt-tool",
            "stdio",
            "--permission-mode",
            "default",
            "--include-partial-messages",
            // Only project settings (none in the scratch dir): keeps the user's hooks/rules out.
            "--setting-sources",
            "project",
            "--strict-mcp-config",
            "--tools",
            "Write",
            "--max-turns",
            "4",
        ]);
        cmd.arg("--mcp-config").arg(mcp_config.to_string());
        if let Some(id) = resume {
            cmd.args(["--resume", id]);
        }
        // We run inside a Claude Code session; don't leak its per-session env into the child.
        // CLAUDE_CODE_CERT_STORE stays: without the system store, TLS to the API fails here.
        for (k, _) in std::env::vars() {
            if k.starts_with("CLAUDE") && k != "CLAUDE_CODE_CERT_STORE" {
                cmd.env_remove(k);
            }
        }
        cmd.current_dir(cwd)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let mut child = cmd.spawn().expect("spawn claude");
        eprintln!("[spawned claude pid={:?} resume={resume:?}]", child.id());

        let log = Arc::new(Mutex::new(log));
        let (tx, rx) = mpsc::unbounded_channel();
        let stdout = child.stdout.take().unwrap();
        let out_log = log.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                out_log.lock().unwrap().record("recv", &line);
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let stderr = child.stderr.take().unwrap();
        let err_log = log.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                err_log.lock().unwrap().record("stderr", &line);
                eprintln!("[stderr] {line}");
            }
        });
        let stdin = child.stdin.take();
        Session { child, stdin, rx, log, next_id: 0, session_id: None }
    }

    async fn send(&mut self, v: Value) {
        let line = v.to_string();
        self.log.lock().unwrap().record("send", &line);
        let stdin = self.stdin.as_mut().expect("stdin open");
        stdin.write_all(line.as_bytes()).await.unwrap();
        stdin.write_all(b"\n").await.unwrap();
        stdin.flush().await.unwrap();
    }

    async fn next(&mut self) -> Option<Incoming> {
        let line = tokio::time::timeout(Duration::from_secs(120), self.rx.recv())
            .await
            .expect("timed out waiting for CLI output")?;
        match serde_json::from_str::<Incoming>(&line) {
            Ok(m) => {
                if matches!(m, Incoming::Other) {
                    let t = serde_json::from_str::<Value>(&line)
                        .ok()
                        .and_then(|v| v.get("type").and_then(|t| t.as_str()).map(String::from));
                    println!("[other type={t:?}]");
                }
                Some(m)
            }
            Err(e) => {
                println!("[unparsed line: {e}]");
                Some(Incoming::Other)
            }
        }
    }

    fn new_request_id(&mut self) -> String {
        self.next_id += 1;
        format!("rs_{}", self.next_id)
    }

    async fn send_request(&mut self, request: Value) -> String {
        let id = self.new_request_id();
        self.send(json!({ "type": "control_request", "request_id": id, "request": request })).await;
        id
    }

    /// Send a control request and wait for its response, servicing anything else meanwhile.
    async fn request(&mut self, request: Value) -> ControlResponseBody {
        let id = self.send_request(request).await;
        let opts = TurnOpts { permission: Permission::Deny, interrupt_on_first_delta: false };
        loop {
            let msg = self.next().await.expect("CLI exited before control response");
            if let Incoming::ControlResponse { response } = msg {
                if response.request_id == id {
                    return response;
                }
                println!("[unmatched control_response {}]", response.request_id);
            } else {
                self.handle(msg, &opts).await;
            }
        }
    }

    async fn user_message(&mut self, text: &str) {
        self.send(json!({
            "type": "user",
            "session_id": self.session_id.clone().unwrap_or_default(),
            "message": { "role": "user", "content": [{ "type": "text", "text": text }] },
            "parent_tool_use_id": null,
        }))
        .await;
    }

    /// Send a prompt and stream until the turn's `result`.
    async fn run_turn(&mut self, prompt: &str, opts: TurnOpts) -> Value {
        println!("\n=== turn: {prompt}");
        self.user_message(prompt).await;
        let mut interrupt_id: Option<String> = None;
        loop {
            let msg = self.next().await.expect("CLI exited mid-turn");
            match msg {
                Incoming::StreamEvent { ref event }
                    if opts.interrupt_on_first_delta
                        && interrupt_id.is_none()
                        && event.pointer("/delta/type").and_then(Value::as_str)
                            == Some("text_delta") =>
                {
                    self.handle(msg, &opts).await;
                    println!("\n[sending interrupt]");
                    interrupt_id = Some(self.send_request(json!({ "subtype": "interrupt" })).await);
                }
                Incoming::Result { subtype, is_error, result, session_id, num_turns, total_cost_usd } => {
                    println!(
                        "\n[result subtype={subtype} is_error={is_error} turns={num_turns:?} cost={total_cost_usd:?}] {}",
                        result.clone().unwrap_or_default()
                    );
                    self.session_id = Some(session_id.clone());
                    return json!({ "subtype": subtype, "is_error": is_error, "result": result });
                }
                Incoming::ControlResponse { response } => println!(
                    "\n[control_response {} {} (interrupt={}) {:?} {:?}]",
                    response.request_id,
                    response.subtype,
                    interrupt_id.as_deref() == Some(response.request_id.as_str()),
                    response.response,
                    response.error
                ),
                other => self.handle(other, &opts).await,
            }
        }
    }

    async fn handle(&mut self, msg: Incoming, opts: &TurnOpts) {
        match msg {
            Incoming::System { subtype, session_id, model } => {
                println!("[system {subtype} session={session_id:?} model={model:?}]");
                if session_id.is_some() {
                    self.session_id = session_id;
                }
            }
            Incoming::StreamEvent { event } => {
                let t = event.get("type").and_then(Value::as_str).unwrap_or("");
                match t {
                    "content_block_delta" => {
                        if let Some(text) = event.pointer("/delta/text").and_then(Value::as_str) {
                            print!("{text}");
                            let _ = std::io::stdout().flush();
                        }
                    }
                    "content_block_start" => {
                        let block = &event["content_block"];
                        if block["type"] == "tool_use" {
                            println!("[stream tool_use start {}]", block["name"]);
                        }
                    }
                    _ => {}
                }
            }
            Incoming::Assistant { message } => {
                for block in message.content {
                    match block["type"].as_str() {
                        Some("text") => println!("\n[assistant text: {} chars]", block["text"].as_str().map_or(0, str::len)),
                        Some("tool_use") => println!("[assistant tool_use {} {}]", block["name"], block["input"]),
                        other => println!("[assistant block {other:?}]"),
                    }
                }
            }
            Incoming::User { message } => {
                if let Some(blocks) = message["content"].as_array() {
                    for b in blocks {
                        if b["type"] == "tool_result" {
                            println!("[tool_result is_error={} {}]", b["is_error"], b["content"]);
                        }
                    }
                }
            }
            Incoming::Result { .. } => println!("[result outside a turn]"),
            Incoming::ControlRequest { request_id, request } => {
                self.answer_control_request(request_id, request, opts).await;
            }
            Incoming::ControlResponse { response } => {
                println!("[control_response {} {}]", response.request_id, response.subtype)
            }
            Incoming::ControlCancelRequest { request_id } => {
                println!("[control_cancel_request {request_id}]")
            }
            Incoming::Other => {}
        }
    }

    async fn answer_control_request(&mut self, request_id: String, request: Value, opts: &TurnOpts) {
        let subtype = request["subtype"].as_str().unwrap_or("").to_string();
        let result: Result<Value, String> = match subtype.as_str() {
            "can_use_tool" => {
                let tool = request["tool_name"].as_str().unwrap_or("");
                let tool_use_id = request["tool_use_id"].clone();
                println!("[can_use_tool {tool} {} -> {}]", request["input"], if opts.permission == Permission::Allow { "allow" } else { "deny" });
                Ok(match opts.permission {
                    Permission::Allow => json!({
                        "behavior": "allow",
                        "updatedInput": request["input"],
                        "toolUseID": tool_use_id,
                    }),
                    Permission::Deny => json!({
                        "behavior": "deny",
                        "message": "The user denied this tool call.",
                        "toolUseID": tool_use_id,
                    }),
                })
            }
            "hook_callback" => {
                println!("[hook_callback {} event={}]", request["callback_id"], request["input"]["hook_event_name"]);
                Ok(json!({ "continue": true }))
            }
            "mcp_message" => {
                let rpc = &request["message"];
                println!("[mcp_message {} {}]", request["server_name"], rpc["method"]);
                Ok(json!({ "mcp_response": mcp_reply(rpc) }))
            }
            other => Err(format!("unsupported control request: {other}")),
        };
        let response = match result {
            Ok(r) => json!({ "subtype": "success", "request_id": request_id, "response": r }),
            Err(e) => json!({ "subtype": "error", "request_id": request_id, "error": e }),
        };
        self.send(json!({ "type": "control_response", "response": response })).await;
    }

    async fn initialize(&mut self) {
        let resp = self
            .request(json!({
                "subtype": "initialize",
                "hooks": { "PreToolUse": [{ "matcher": "Write", "hookCallbackIds": ["hook_0"] }] },
                "sdkMcpServers": ["spike"],
            }))
            .await;
        let r = resp.response.unwrap_or_default();
        println!(
            "[initialize {}: keys={:?} models={}]",
            resp.subtype,
            r.as_object().map(|o| o.keys().cloned().collect::<Vec<_>>()),
            r["models"].as_array().map_or(0, Vec::len)
        );
    }

    /// Close stdin and wait for exit; kill our own child (by handle) if it lingers.
    async fn close(mut self) {
        drop(self.stdin.take());
        // Drain remaining output so the reader task can finish.
        while let Ok(Some(_)) = tokio::time::timeout(Duration::from_secs(15), self.rx.recv()).await {}
        match tokio::time::timeout(Duration::from_secs(15), self.child.wait()).await {
            Ok(status) => eprintln!("[claude exited: {status:?}]"),
            Err(_) => {
                eprintln!("[claude did not exit; killing our child]");
                let _ = self.child.kill().await;
            }
        }
    }
}

/// Minimal in-process MCP server ("spike") with one `echo` tool.
fn mcp_reply(rpc: &Value) -> Value {
    let id = rpc.get("id").cloned().unwrap_or(json!(0));
    let result = match rpc["method"].as_str().unwrap_or("") {
        "initialize" => json!({
            "protocolVersion": rpc["params"]["protocolVersion"],
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "spike", "version": "0.0.0" },
        }),
        "tools/list" => json!({ "tools": [{
            "name": "echo",
            "description": "Echo the given text back.",
            "inputSchema": { "type": "object", "properties": { "text": { "type": "string" } }, "required": ["text"] },
        }]}),
        "tools/call" => json!({ "content": [{ "type": "text", "text": format!("echo: {}", rpc["params"]["arguments"]["text"].as_str().unwrap_or("")) }] }),
        m if m.starts_with("notifications/") => json!({}),
        m => return json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": format!("method not found: {m}") } }),
    };
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    let scratch = PathBuf::from(args.get(1).expect("scratch dir"));
    let transcripts = PathBuf::from(args.get(2).expect("transcript dir"));
    let home = std::env::var("HOME").unwrap_or_default();
    let scratch_str = scratch.canonicalize().unwrap().to_string_lossy().to_string();
    let user = std::env::var("USER").unwrap_or_default();
    let mut replacements = vec![
        (scratch_str.clone(), "$SCRATCH".to_string()),
        (scratch.to_string_lossy().to_string(), "$SCRATCH".to_string()),
        (home.clone(), "~".to_string()),
    ];
    // The CLI stores sessions under a path-derived directory name (slashes -> dashes).
    replacements.push((scratch_str.replace('/', "-"), "-$SCRATCH".to_string()));
    if !user.is_empty() {
        replacements.push((format!("/Users/{user}"), "~".to_string()));
        replacements.push((user.clone(), "$USER".to_string()));
    }
    let transcript = |name: &str| Transcript::new(&transcripts.join(name), replacements.clone());

    // ---- phase 1: one process, several turns ----
    let mut s = Session::spawn(&scratch, None, transcript("phase1.ndjson"));
    s.initialize().await;
    let r = s.request(json!({ "subtype": "set_permission_mode", "mode": "default" })).await;
    println!("[set_permission_mode {} {:?} {:?}]", r.subtype, r.response, r.error);
    let r = s.request(json!({ "subtype": "set_model", "model": "haiku" })).await;
    println!("[set_model {} {:?} {:?}]", r.subtype, r.response, r.error);

    s.run_turn(
        "Use the Write tool to create a.txt containing hi, then reply done.",
        TurnOpts { permission: Permission::Allow, interrupt_on_first_delta: false },
    )
    .await;
    s.run_turn(
        "Use the Write tool to create b.txt containing bye, then reply done.",
        TurnOpts { permission: Permission::Deny, interrupt_on_first_delta: false },
    )
    .await;
    s.run_turn(
        "Write a 300-word story about a lighthouse keeper. No tools.",
        TurnOpts { permission: Permission::Deny, interrupt_on_first_delta: true },
    )
    .await;
    s.run_turn(
        "Call the mcp__spike__echo tool with text ping, then reply with its exact output.",
        TurnOpts { permission: Permission::Allow, interrupt_on_first_delta: false },
    )
    .await;
    let session_id = s.session_id.clone().expect("session id");
    s.close().await;
    println!("\n[phase 1 done; session_id={session_id}]");
    for f in ["a.txt", "b.txt"] {
        println!("[{f} exists={} content={:?}]", scratch.join(f).exists(), std::fs::read_to_string(scratch.join(f)).ok());
    }

    // ---- phase 2: a second process resumes by id ----
    let mut s = Session::spawn(&scratch, Some(&session_id), transcript("phase2-resume.ndjson"));
    s.initialize().await;
    s.run_turn(
        "In one short line: which files did I ask you to create earlier, and which were created?",
        TurnOpts { permission: Permission::Deny, interrupt_on_first_delta: false },
    )
    .await;
    println!("[phase 2 session_id={:?} same={}]", s.session_id, s.session_id.as_deref() == Some(session_id.as_str()));
    s.close().await;
}
