//! Multi-provider engine tests: Claude and ACP/Antigravity side by side, account
//! disambiguation, `SessionBound` canonical session ids, permission approval, and resume
//! across an engine restart.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nc_acp::{AcpSession, SessionOptions};
use nc_agent::{
    AgentSession, AuthStatus, BoxFuture, LoginHandle, ModelInfo, Provider, Result as AgentResult,
    StartRequest, StartedSession, Transport,
};
use nc_claude::testkit::fake::{Fake, Step};
use nc_claude::{Session as ClaudeSession, Start};
use nc_protocol::{ItemKind, RequestStatus, ThreadDetail, ThreadStatus, TurnStatus};
use nc_server::{Config, Engine};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

fn tmp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("nc-providers-{name}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn config(home: PathBuf) -> Config {
    Config {
        home,
        claude: PathBuf::from("/fake/claude"),
        git: nc_server::testkit::git(),
        env: vec![],
        permission_mode: "default".into(),
        interrupt_grace: Duration::from_secs(5),
    }
}

async fn wait_for(
    engine: &Engine,
    thread_id: &str,
    pred: impl Fn(&ThreadDetail) -> bool,
) -> ThreadDetail {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(d) = engine.thread(thread_id).unwrap()
            && pred(&d)
        {
            return d;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for thread state: {:?}",
            engine.thread(thread_id)
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

/// Fake Claude provider using `nc_claude::testkit::fake::Fake`.
struct FakeClaudeProvider(Fake);

impl Provider for FakeClaudeProvider {
    fn kind(&self) -> &'static str {
        "claude"
    }

    fn name(&self) -> &'static str {
        "Claude"
    }

    fn default_model(&self) -> &'static str {
        "haiku"
    }

    fn models(&self) -> Vec<ModelInfo> {
        vec![ModelInfo {
            id: "haiku".into(),
            name: "Haiku".into(),
            description: "Fast".into(),
            supports_auto_mode: Some(true),
        }]
    }

    fn start(&self, req: StartRequest) -> BoxFuture<'_, AgentResult<StartedSession>> {
        let start = if req.resume {
            Start::Resume {
                session_id: req.session_id,
            }
        } else {
            Start::New {
                session_id: req.session_id,
            }
        };
        let transport = self.0.launch(&start);
        Box::pin(async move {
            let (session, rx, _) = ClaudeSession::start(transport, None).await?;
            Ok((Arc::new(session) as Arc<dyn AgentSession>, rx))
        })
    }

    fn check_auth<'a>(
        &'a self,
        _config_dir: &'a Path,
        _env: &'a [(String, String)],
    ) -> BoxFuture<'a, AgentResult<Option<AuthStatus>>> {
        Box::pin(async { Ok(None) })
    }

    fn start_login<'a>(
        &'a self,
        _config_dir: &'a Path,
        _env: &'a [(String, String)],
    ) -> BoxFuture<'a, AgentResult<LoginHandle>> {
        Box::pin(async { Err(nc_agent::Error::Refused("fake".into())) })
    }
}

/// Fake Antigravity provider speaking real ACP JSON-RPC 2.0 to `nc_acp::AcpSession`.
#[derive(Clone, Default)]
struct FakeAcpProvider {
    seen_resumes: Arc<Mutex<Vec<String>>>,
}

impl Provider for FakeAcpProvider {
    fn kind(&self) -> &'static str {
        "antigravity"
    }

    fn name(&self) -> &'static str {
        "Antigravity"
    }

    fn default_model(&self) -> &'static str {
        "gemini-4-neon"
    }

    fn models(&self) -> Vec<ModelInfo> {
        vec![ModelInfo {
            id: "gemini-4-neon".into(),
            name: "Gemini 4 Neon".into(),
            description: "Reasoning".into(),
            supports_auto_mode: Some(true),
        }]
    }

    fn start(&self, req: StartRequest) -> BoxFuture<'_, AgentResult<StartedSession>> {
        let seen_resumes = self.seen_resumes.clone();
        Box::pin(async move {
            let (client_in, peer_in) = tokio::io::duplex(64 * 1024);
            let (peer_out, client_out) = tokio::io::duplex(64 * 1024);
            let transport = Transport {
                stdin: Box::new(client_in),
                stdout: Box::new(client_out),
                stderr: None,
                child: None,
            };

            tokio::spawn(async move {
                let mut reader = BufReader::new(peer_in).lines();
                let mut writer = peer_out;
                let mut send = async |v: Value| {
                    let line = format!("{v}\n");
                    let _ = writer.write_all(line.as_bytes()).await;
                    let _ = writer.flush().await;
                };
                let mut active_sid = String::from("acp-canonical-session-42");

                while let Ok(Some(line)) = reader.next_line().await {
                    let msg: Value = serde_json::from_str(&line).unwrap();
                    let id = msg.get("id").cloned();
                    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                    match method {
                        "initialize" => {
                            send(json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "protocolVersion": 1,
                                    "agentInfo": { "name": "agy", "version": "1.6.1" },
                                    "agentCapabilities": { "loadSession": true }
                                }
                            }))
                            .await;
                        }
                        "authenticate" => {
                            send(json!({ "jsonrpc": "2.0", "id": id, "result": {} })).await;
                        }
                        "session/new" => {
                            send(json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": { "sessionId": active_sid }
                            }))
                            .await;
                        }
                        "session/resume" => {
                            let requested =
                                msg["params"]["sessionId"].as_str().unwrap_or("").to_owned();
                            seen_resumes.lock().unwrap().push(requested.clone());
                            active_sid = requested;
                            send(json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": { "sessionId": active_sid }
                            }))
                            .await;
                        }
                        "session/set_mode" | "session/set_config_option" => {
                            send(json!({ "jsonrpc": "2.0", "id": id, "result": {} })).await;
                        }
                        "session/prompt" => {
                            let prompt_text =
                                msg["params"]["prompt"][0]["text"].as_str().unwrap_or("");
                            if prompt_text.contains("approve") {
                                // Ask for permission before finishing.
                                send(json!({
                                    "jsonrpc": "2.0",
                                    "method": "session/update",
                                    "params": {
                                        "sessionId": active_sid,
                                        "update": {
                                            "sessionUpdate": "tool_call",
                                            "toolCallId": "tc-1",
                                            "title": "Run shell command",
                                            "kind": "execute",
                                            "rawInput": { "command": "echo hi" }
                                        }
                                    }
                                }))
                                .await;
                                send(json!({
                                    "jsonrpc": "2.0",
                                    "id": 99,
                                    "method": "session/request_permission",
                                    "params": {
                                        "sessionId": active_sid,
                                        "toolCall": {
                                            "toolCallId": "tc-1",
                                            "title": "Run shell command",
                                            "rawInput": { "command": "echo hi" }
                                        },
                                        "options": [
                                            { "optionId": "allow_once", "name": "Allow", "kind": "allow_once" },
                                            { "optionId": "reject_once", "name": "Deny", "kind": "reject_once" }
                                        ]
                                    }
                                }))
                                .await;
                                // Wait for permission answer.
                                while let Ok(Some(resp_line)) = reader.next_line().await {
                                    let resp: Value = serde_json::from_str(&resp_line).unwrap();
                                    if resp.get("id") == Some(&json!(99)) {
                                        break;
                                    }
                                }
                            }
                            send(json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": active_sid,
                                    "update": {
                                        "sessionUpdate": "agent_message_chunk",
                                        "content": { "type": "text", "text": format!("acp:{prompt_text}") }
                                    }
                                }
                            }))
                            .await;
                            send(json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": { "stopReason": "end_turn" }
                            }))
                            .await;
                        }
                        _ => {}
                    }
                }
            });

            let opts = SessionOptions {
                cwd: req.cwd,
                add_dirs: req.add_dirs,
                model: req.model,
                permission_mode: req.permission_mode,
                resume_session_id: req.resume.then_some(req.session_id),
                auth_method_id: Some("oauth-personal".into()),
                client_name: "nix3code".into(),
                mcp_servers: req.mcp_servers,
            };
            let (session, rx) = AcpSession::start(transport, opts, None).await?;
            Ok((Arc::new(session) as Arc<dyn AgentSession>, rx))
        })
    }

    fn check_auth<'a>(
        &'a self,
        _config_dir: &'a Path,
        _env: &'a [(String, String)],
    ) -> BoxFuture<'a, AgentResult<Option<AuthStatus>>> {
        Box::pin(async { Ok(None) })
    }

    fn start_login<'a>(
        &'a self,
        _config_dir: &'a Path,
        _env: &'a [(String, String)],
    ) -> BoxFuture<'a, AgentResult<LoginHandle>> {
        Box::pin(async { Err(nc_agent::Error::Refused("fake".into())) })
    }
}

#[tokio::test]
async fn claude_and_antigravity_run_side_by_side_and_resume_canonical_acp_session() {
    let home = tmp("multi");
    let project_dir = tmp("project");
    let claude = Fake::default();
    claude.script(vec![Step::Text("hello from claude".into())]);
    let acp = FakeAcpProvider::default();

    let providers = |claude: Fake, acp: FakeAcpProvider| -> Vec<Arc<dyn Provider>> {
        vec![Arc::new(FakeClaudeProvider(claude)), Arc::new(acp)]
    };

    let engine =
        Engine::open_with_providers(config(home.clone()), providers(claude.clone(), acp.clone()))
            .unwrap();
    engine.set_confinement_mode(nc_server::ConfinementMode::Disabled);
    engine.recover().await.unwrap();

    // Catalog reports both providers and their models.
    let catalog = engine.catalog();
    let kinds: Vec<&str> = catalog.providers.iter().map(|p| p.kind.as_str()).collect();
    assert_eq!(kinds, vec!["claude", "antigravity"]);

    // Same login label is allowed across distinct providers, refused within the same provider.
    let claude_acct = engine
        .add_account_for("claude", "work", None, None)
        .unwrap();
    let agy_acct = engine
        .add_account_for("antigravity", "work", None, None)
        .unwrap();
    assert!(
        engine
            .add_account_for("antigravity", "work", None, None)
            .is_err()
    );
    assert!(
        engine
            .add_account_for("unknown", "work", None, None)
            .is_err()
    );

    let project = engine.add_project(&project_dir, "demo").unwrap();

    // 1. Run a Claude thread.
    let claude_thread = engine
        .create_thread(&project, &claude_acct, "claude test", "haiku")
        .unwrap();
    engine.send(&claude_thread, "hi").await.unwrap();
    let d = wait_for(&engine, &claude_thread, |d| {
        d.turns.len() == 1 && d.turns[0].status == TurnStatus::Completed
    })
    .await;
    assert!(
        d.items
            .iter()
            .any(|i| i.kind == ItemKind::AssistantText && i.text == "hello from claude")
    );

    // 2. Run an Antigravity thread with a permission approval; verify SessionBound updates its id.
    let agy_thread = engine
        .create_thread(&project, &agy_acct, "agy test", "gemini-4-neon")
        .unwrap();
    let placeholder_sid = engine
        .thread(&agy_thread)
        .unwrap()
        .unwrap()
        .thread
        .provider_session_id;
    assert_ne!(placeholder_sid, "acp-canonical-session-42");

    engine.send(&agy_thread, "please approve").await.unwrap();
    let waiting = wait_for(&engine, &agy_thread, |d| {
        d.thread.status == ThreadStatus::Waiting && d.requests.len() == 1
    })
    .await;
    assert_eq!(
        waiting.thread.provider_session_id,
        "acp-canonical-session-42"
    );
    assert_eq!(waiting.requests[0].status, RequestStatus::Pending);

    engine
        .respond(&agy_thread, &waiting.requests[0].id, true)
        .await
        .unwrap();
    let done = wait_for(&engine, &agy_thread, |d| {
        d.turns.len() == 1 && d.turns[0].status == TurnStatus::Completed
    })
    .await;
    assert!(
        done.items
            .iter()
            .any(|i| i.kind == ItemKind::AssistantText && i.text == "acp:please approve")
    );

    // 3. Restart the engine and send turn 2 on the Antigravity thread: ACP must receive
    //    `session/resume` with the canonical bound session id, not the placeholder.
    engine.shutdown().await;
    drop(engine);

    let engine2 =
        Engine::open_with_providers(config(home.clone()), providers(claude.clone(), acp.clone()))
            .unwrap();
    engine2.set_confinement_mode(nc_server::ConfinementMode::Disabled);
    engine2.recover().await.unwrap();
    engine2.send(&agy_thread, "second turn").await.unwrap();
    let done2 = wait_for(&engine2, &agy_thread, |d| {
        d.turns.len() == 2 && d.turns[1].status == TurnStatus::Completed
    })
    .await;
    assert!(
        done2
            .items
            .iter()
            .any(|i| i.kind == ItemKind::AssistantText && i.text == "acp:second turn")
    );
    assert_eq!(
        acp.seen_resumes.lock().unwrap().as_slice(),
        &["acp-canonical-session-42"]
    );
}

/// Scripted in-process fake `codex app-server --stdio` peer driven through `nc-server::Engine`.
struct FakeCodexProvider {
    seen_resumes: Arc<Mutex<Vec<String>>>,
}

impl FakeCodexProvider {
    fn new() -> Self {
        Self {
            seen_resumes: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

impl Provider for FakeCodexProvider {
    fn kind(&self) -> &'static str {
        "codex"
    }

    fn name(&self) -> &'static str {
        "Codex"
    }

    fn default_model(&self) -> &'static str {
        "gpt-5.4"
    }

    fn models(&self) -> Vec<ModelInfo> {
        nc_codex::provider::default_models()
    }

    fn start(&self, req: StartRequest) -> BoxFuture<'_, AgentResult<StartedSession>> {
        let seen_resumes = self.seen_resumes.clone();
        Box::pin(async move {
            let (client_in, server_in) = tokio::io::duplex(65536);
            let (server_out, client_out) = tokio::io::duplex(65536);
            let transport = Transport {
                stdin: Box::new(client_in),
                stdout: Box::new(client_out),
                stderr: None,
                child: None,
            };

            tokio::spawn(async move {
                let mut lines = BufReader::new(server_in).lines();
                let mut out = server_out;
                let mut send = async |v: Value| {
                    let mut s = serde_json::to_string(&v).unwrap();
                    s.push('\n');
                    let _ = out.write_all(s.as_bytes()).await;
                    let _ = out.flush().await;
                };
                let mut turn_num: u32 = 0;

                while let Ok(Some(line)) = lines.next_line().await {
                    let msg: Value = serde_json::from_str(&line).unwrap();
                    let Some(method) = msg["method"].as_str() else {
                        continue;
                    };
                    let id = msg["id"].clone();
                    match method {
                        "initialize" => {
                            send(json!({
                                "id": id,
                                "result": {
                                    "userAgent": "codex-cli/0.179.0",
                                    "codexHome": "/tmp/codex-fake",
                                    "platformFamily": "unix",
                                    "platformOs": "linux",
                                }
                            }))
                            .await;
                        }
                        "thread/start" => {
                            assert_eq!(msg["params"]["approvalsReviewer"], "user");
                            assert_eq!(msg["params"]["approvalPolicy"], "untrusted");
                            send(json!({
                                "id": id,
                                "result": {
                                    "approvalPolicy": "untrusted",
                                    "approvalsReviewer": "user",
                                    "cwd": msg["params"]["cwd"],
                                    "model": "gpt-5.4",
                                    "modelProvider": "openai",
                                    "sandbox": "workspace-write",
                                    "thread": { "id": "codex-thread-99" }
                                }
                            }))
                            .await;
                        }
                        "thread/resume" => {
                            let tid = msg["params"]["threadId"].as_str().unwrap().to_owned();
                            seen_resumes.lock().unwrap().push(tid.clone());
                            send(json!({
                                "id": id,
                                "result": {
                                    "approvalPolicy": "untrusted",
                                    "approvalsReviewer": "user",
                                    "cwd": msg["params"]["cwd"],
                                    "model": "gpt-5.4",
                                    "modelProvider": "openai",
                                    "sandbox": "workspace-write",
                                    "thread": { "id": tid }
                                }
                            }))
                            .await;
                        }
                        "turn/start" => {
                            turn_num += 1;
                            let turn_id = format!("t-{turn_num}");
                            let prompt = msg["params"]["input"][0]["text"]
                                .as_str()
                                .unwrap_or("")
                                .to_owned();
                            send(json!({
                                "id": id,
                                "result": { "turn": { "id": turn_id, "status": "inProgress" } }
                            }))
                            .await;

                            if prompt == "crash" {
                                send(json!({
                                    "method": "item/agentMessage/delta",
                                    "params": { "threadId": "codex-thread-99", "turnId": turn_id, "itemId": "m-crash", "delta": "partial before crash" }
                                }))
                                .await;
                                // Drop connection mid-turn to simulate child death.
                                return;
                            }

                            if prompt == "slow" {
                                send(json!({
                                    "method": "item/agentMessage/delta",
                                    "params": { "threadId": "codex-thread-99", "turnId": turn_id, "itemId": "m-slow", "delta": "working..." }
                                }))
                                .await;
                                // Wait for turn/interrupt from the engine.
                                while let Ok(Some(next)) = lines.next_line().await {
                                    let req: Value = serde_json::from_str(&next).unwrap();
                                    if req["method"] == "turn/interrupt" {
                                        send(json!({ "id": req["id"], "result": {} })).await;
                                        send(json!({
                                            "method": "turn/completed",
                                            "params": {
                                                "threadId": "codex-thread-99",
                                                "turn": { "id": turn_id, "status": "interrupted" }
                                            }
                                        }))
                                        .await;
                                        break;
                                    }
                                }
                                continue;
                            }

                            if prompt == "approve" || prompt == "refuse" {
                                send(json!({
                                    "id": 500 + turn_num,
                                    "method": "item/commandExecution/requestApproval",
                                    "params": {
                                        "threadId": "codex-thread-99",
                                        "turnId": turn_id,
                                        "itemId": format!("cmd-{turn_num}"),
                                        "startedAtMs": 1000,
                                        "command": "echo test",
                                        "cwd": "/tmp/repo"
                                    }
                                }))
                                .await;
                                let ans_line = lines.next_line().await.unwrap().unwrap();
                                let ans: Value = serde_json::from_str(&ans_line).unwrap();
                                let decision = ans["result"]["decision"].as_str().unwrap_or("");
                                send(json!({
                                    "method": "item/agentMessage/delta",
                                    "params": {
                                        "threadId": "codex-thread-99",
                                        "turnId": turn_id,
                                        "itemId": format!("m-{turn_num}"),
                                        "delta": format!("decision:{decision}")
                                    }
                                }))
                                .await;
                                send(json!({
                                    "method": "turn/completed",
                                    "params": {
                                        "threadId": "codex-thread-99",
                                        "turn": { "id": turn_id, "status": "completed" }
                                    }
                                }))
                                .await;
                                continue;
                            }

                            send(json!({
                                "method": "item/agentMessage/delta",
                                "params": {
                                    "threadId": "codex-thread-99",
                                    "turnId": turn_id,
                                    "itemId": format!("m-{turn_num}"),
                                    "delta": format!("codex:{prompt}")
                                }
                            }))
                            .await;
                            send(json!({
                                "method": "turn/completed",
                                "params": {
                                    "threadId": "codex-thread-99",
                                    "turn": { "id": turn_id, "status": "completed" }
                                }
                            }))
                            .await;
                        }
                        _ => {}
                    }
                }
            });

            let opts = nc_codex::SessionOptions {
                cwd: req.cwd,
                add_dirs: req.add_dirs,
                model: req.model,
                permission_mode: req.permission_mode,
                resume_session_id: req.resume.then_some(req.session_id),
                client_name: "nix3code".into(),
                mcp_servers: req.mcp_servers,
                externally_confined: false,
            };
            let (session, rx) = nc_codex::CodexSession::start(transport, opts, None).await?;
            Ok((Arc::new(session) as Arc<dyn AgentSession>, rx))
        })
    }

    fn check_auth<'a>(
        &'a self,
        _config_dir: &'a Path,
        _env: &'a [(String, String)],
    ) -> BoxFuture<'a, AgentResult<Option<AuthStatus>>> {
        Box::pin(async { Ok(None) })
    }

    fn start_login<'a>(
        &'a self,
        _config_dir: &'a Path,
        _env: &'a [(String, String)],
    ) -> BoxFuture<'a, AgentResult<LoginHandle>> {
        Box::pin(async { Err(nc_agent::Error::Refused("no fake login".into())) })
    }
}

#[tokio::test]
async fn codex_engine_handles_streaming_approvals_refusal_interrupt_and_crash_recovery() {
    let dir = tmp("codex");
    let home = dir.join("home");
    let project_dir = dir.join("project");
    std::fs::create_dir_all(&project_dir).unwrap();

    let codex = Arc::new(FakeCodexProvider::new());
    let providers: Vec<Arc<dyn Provider>> =
        vec![Arc::new(FakeClaudeProvider(Fake::default())), codex.clone()];
    let engine = Engine::open_with_providers(config(home), providers).unwrap();
    engine.set_confinement_mode(nc_server::ConfinementMode::Disabled);
    engine.recover().await.unwrap();

    let acct = engine.add_account_for("codex", "work", None, None).unwrap();
    let project = engine.add_project(&project_dir, "demo").unwrap();
    let thread = engine
        .create_thread(&project, &acct, "codex test", "gpt-5.4")
        .unwrap();

    // 1. Command approval -> allow ("accept")
    engine.send(&thread, "approve").await.unwrap();
    let waiting = wait_for(&engine, &thread, |d| {
        d.thread.status == ThreadStatus::Waiting && d.requests.len() == 1
    })
    .await;
    assert_eq!(waiting.thread.provider_session_id, "codex-thread-99");
    engine
        .respond(&thread, &waiting.requests[0].id, true)
        .await
        .unwrap();
    let d1 = wait_for(&engine, &thread, |d| {
        d.turns.len() == 1 && d.turns[0].status == TurnStatus::Completed
    })
    .await;
    assert!(
        d1.items
            .iter()
            .any(|i| i.kind == ItemKind::AssistantText && i.text == "decision:accept")
    );

    // 2. Command approval -> refusal ("decline")
    engine.send(&thread, "refuse").await.unwrap();
    let waiting2 = wait_for(&engine, &thread, |d| {
        d.thread.status == ThreadStatus::Waiting && d.requests.len() == 2
    })
    .await;
    let req2 = waiting2
        .requests
        .iter()
        .find(|r| r.status == RequestStatus::Pending)
        .unwrap();
    engine.respond(&thread, &req2.id, false).await.unwrap();
    let d2 = wait_for(&engine, &thread, |d| {
        d.turns.len() == 2 && d.turns[1].status == TurnStatus::Completed
    })
    .await;
    assert!(
        d2.items
            .iter()
            .any(|i| i.kind == ItemKind::AssistantText && i.text == "decision:decline")
    );

    // 3. Interrupt mid-turn
    engine.send(&thread, "slow").await.unwrap();
    wait_for(&engine, &thread, |d| {
        d.items
            .iter()
            .any(|i| i.kind == ItemKind::AssistantText && i.text == "working...")
    })
    .await;
    engine.interrupt(&thread).await.unwrap();
    wait_for(&engine, &thread, |d| {
        d.turns.len() == 3 && d.turns[2].status == TurnStatus::Interrupted
    })
    .await;

    // 4. Process dies mid-turn -> turn fails cleanly, next turn resumes `codex-thread-99`
    engine.send(&thread, "crash").await.unwrap();
    wait_for(&engine, &thread, |d| {
        d.turns.len() == 4 && d.turns[3].status == TurnStatus::Failed
    })
    .await;

    engine.send(&thread, "recovered").await.unwrap();
    let d5 = wait_for(&engine, &thread, |d| {
        d.turns.len() == 5 && d.turns[4].status == TurnStatus::Completed
    })
    .await;
    assert!(
        d5.items
            .iter()
            .any(|i| i.kind == ItemKind::AssistantText && i.text == "codex:recovered")
    );
    assert_eq!(
        codex.seen_resumes.lock().unwrap().as_slice(),
        &["codex-thread-99"]
    );
    engine.shutdown().await;
}

#[tokio::test]
async fn engine_accepts_auto_mode_and_records_conservative_fallback_visibly() {
    let dir = tmp("auto-fallback");
    let home = dir.join("home");
    let project = dir.join("repo");
    std::fs::create_dir_all(&project).unwrap();

    // Fake Codex provider that downgrades auto_review -> user to exercise end-to-end fallback.
    struct DowngradingCodexProvider;

    impl Provider for DowngradingCodexProvider {
        fn kind(&self) -> &'static str {
            "codex"
        }
        fn name(&self) -> &'static str {
            "Codex"
        }
        fn default_model(&self) -> &'static str {
            "default"
        }
        fn models(&self) -> Vec<ModelInfo> {
            nc_codex::provider::default_models()
        }
        fn start(&self, req: StartRequest) -> BoxFuture<'_, AgentResult<StartedSession>> {
            Box::pin(async move {
                let (client_in, peer_in) = tokio::io::duplex(64 * 1024);
                let (peer_out, client_out) = tokio::io::duplex(64 * 1024);
                let transport = Transport {
                    stdin: Box::new(client_in),
                    stdout: Box::new(client_out),
                    stderr: None,
                    child: None,
                };
                tokio::spawn(async move {
                    let mut reader = BufReader::new(peer_in);
                    let mut writer = peer_out;
                    let mut line = String::new();
                    loop {
                        line.clear();
                        if reader.read_line(&mut line).await.unwrap() == 0 {
                            break;
                        }
                        let msg: Value = serde_json::from_str(line.trim()).unwrap();
                        let method = msg["method"].as_str().unwrap_or("");
                        let id = msg.get("id").cloned();
                        match method {
                            "initialize" => {
                                let out = json!({
                                    "id": id.unwrap(),
                                    "result": { "userAgent": "codex/0.179.0" }
                                });
                                writer
                                    .write_all(format!("{out}\n").as_bytes())
                                    .await
                                    .unwrap();
                            }
                            "initialized" => {}
                            "thread/start" => {
                                let out = json!({
                                    "id": id.unwrap(),
                                    "result": {
                                        "approvalPolicy": "on-request",
                                        "approvalsReviewer": "user",
                                        "cwd": msg["params"]["cwd"],
                                        "model": "gpt-5.4",
                                        "modelProvider": "openai",
                                        "sandbox": "workspace-write",
                                        "thread": { "id": "codex-auto-fallback" }
                                    }
                                });
                                writer
                                    .write_all(format!("{out}\n").as_bytes())
                                    .await
                                    .unwrap();
                            }
                            "turn/start" => {
                                assert_eq!(msg["params"]["approvalPolicy"], "untrusted");
                                assert_eq!(msg["params"]["approvalsReviewer"], "user");
                                for ev in [
                                    json!({
                                        "id": id.unwrap(),
                                        "result": { "turn": { "id": "t1", "status": "inProgress", "items": [], "error": null } }
                                    }),
                                    json!({
                                        "method": "item/completed",
                                        "params": {
                                            "threadId": "codex-auto-fallback",
                                            "turnId": "t1",
                                            "item": { "type": "agentMessage", "id": "m1", "text": "ok" }
                                        }
                                    }),
                                    json!({
                                        "method": "turn/completed",
                                        "params": {
                                            "threadId": "codex-auto-fallback",
                                            "turn": { "id": "t1", "status": "completed", "items": [], "error": null }
                                        }
                                    }),
                                ] {
                                    writer
                                        .write_all(format!("{ev}\n").as_bytes())
                                        .await
                                        .unwrap();
                                }
                            }
                            _ => {}
                        }
                    }
                });
                let opts = nc_codex::SessionOptions {
                    cwd: req.cwd,
                    add_dirs: req.add_dirs,
                    model: req.model,
                    permission_mode: req.permission_mode,
                    resume_session_id: req.resume.then_some(req.session_id),
                    client_name: "nix3code".into(),
                    mcp_servers: req.mcp_servers,
                    externally_confined: false,
                };
                let (session, rx) = nc_codex::CodexSession::start(transport, opts, None).await?;
                Ok((Arc::new(session) as Arc<dyn AgentSession>, rx))
            })
        }
        fn check_auth<'a>(
            &'a self,
            _config_dir: &'a Path,
            _env: &'a [(String, String)],
        ) -> BoxFuture<'a, AgentResult<Option<AuthStatus>>> {
            Box::pin(async { Ok(None) })
        }
        fn start_login<'a>(
            &'a self,
            _config_dir: &'a Path,
            _env: &'a [(String, String)],
        ) -> BoxFuture<'a, AgentResult<LoginHandle>> {
            Box::pin(async { Err(nc_agent::Error::Refused("fake".into())) })
        }
    }

    let providers: Vec<Arc<dyn Provider>> = vec![Arc::new(DowngradingCodexProvider)];
    let engine = Engine::open_with_providers(config(home), providers).unwrap();
    engine.set_confinement_mode(nc_server::ConfinementMode::Disabled);

    let account = engine
        .add_account_for("codex", "Codex", None, None)
        .unwrap();
    let (thread, _) = engine
        .start_thread_with_mode(
            &project,
            &[],
            &account,
            "default",
            "hello",
            false,
            Some("auto"),
        )
        .await
        .unwrap();

    let detail = wait_for(&engine, &thread, |d| {
        d.turns.len() == 1 && d.turns[0].status == TurnStatus::Completed
    })
    .await;

    // Server visibly downgraded the thread's persisted mode back to conservative default.
    assert_eq!(detail.thread.permission_mode, "default");
    assert!(detail.items.iter().any(|i| {
        i.kind == ItemKind::ToolCall
            && i.tool.as_ref().is_some_and(|t| t.name == "PermissionMode")
            && i.is_error
    }));

    // Explicit separate bypassPermissions is accepted by set_thread_mode while invalid modes fail.
    engine
        .set_thread_mode(&thread, "bypassPermissions")
        .await
        .unwrap();
    assert_eq!(
        engine
            .thread(&thread)
            .unwrap()
            .unwrap()
            .thread
            .permission_mode,
        "bypassPermissions"
    );
    assert!(engine.set_thread_mode(&thread, "bogus").await.is_err());

    engine.shutdown().await;
}

#[tokio::test]
async fn codex_guardian_override_and_composer_attachments_end_to_end() {
    use base64::Engine as _;

    let dir = tmp("guardian-attach");
    let home = dir.join("home");
    let project = dir.join("proj");
    std::fs::create_dir_all(&project).unwrap();

    let captured_override = Arc::new(Mutex::new(None::<Value>));
    let override_slot = captured_override.clone();

    struct GuardianCodexProvider {
        override_slot: Arc<Mutex<Option<Value>>>,
    }

    impl Provider for GuardianCodexProvider {
        fn kind(&self) -> &'static str {
            "codex"
        }
        fn name(&self) -> &'static str {
            "Codex"
        }
        fn default_model(&self) -> &'static str {
            "gpt-5.4"
        }
        fn models(&self) -> Vec<ModelInfo> {
            vec![ModelInfo {
                id: "gpt-5.4".into(),
                name: "GPT-5.4".into(),
                description: "Fake".into(),
                supports_auto_mode: Some(true),
            }]
        }
        fn start(&self, req: StartRequest) -> BoxFuture<'_, AgentResult<StartedSession>> {
            let slot = self.override_slot.clone();
            Box::pin(async move {
                let (c_in, p_out) = tokio::io::duplex(64 * 1024);
                let (p_in, c_out) = tokio::io::duplex(64 * 1024);
                let transport = Transport {
                    stdin: Box::new(c_in),
                    stdout: Box::new(c_out),
                    stderr: None,
                    child: None,
                };
                let cwd_str = req.cwd.to_string_lossy().into_owned();
                tokio::spawn(async move {
                    let mut r = BufReader::new(p_out).lines();
                    let mut w = p_in;
                    async fn send_json(w: &mut tokio::io::DuplexStream, v: Value) {
                        let s = format!("{v}\n");
                        let _ = w.write_all(s.as_bytes()).await;
                        let _ = w.flush().await;
                    }
                    while let Ok(Some(line)) = r.next_line().await {
                        let msg: Value = serde_json::from_str(&line).unwrap();
                        match msg["method"].as_str().unwrap_or("") {
                            "initialize" => {
                                send_json(
                                    &mut w,
                                    json!({ "id": msg["id"], "result": { "userAgent": "codex/0.179.0" } }),
                                )
                                .await;
                            }
                            "thread/start" | "thread/resume" => {
                                send_json(
                                    &mut w,
                                    json!({
                                        "id": msg["id"],
                                        "result": {
                                            "approvalPolicy": "on-request",
                                            "approvalsReviewer": "auto_review",
                                            "cwd": cwd_str,
                                            "model": "gpt-5.4",
                                            "sandbox": "workspace-write",
                                            "thread": { "id": "codex-ov-thr" }
                                        }
                                    }),
                                )
                                .await;
                            }
                            "turn/start" => {
                                send_json(
                                    &mut w,
                                    json!({
                                        "id": msg["id"],
                                        "result": { "turn": { "id": "t1", "status": "inProgress", "items": [], "error": null } }
                                    }),
                                )
                                .await;
                                send_json(
                                    &mut w,
                                    json!({
                                        "method": "item/autoApprovalReview/completed",
                                        "params": {
                                            "threadId": "codex-ov-thr",
                                            "turnId": "t1",
                                            "reviewId": "rev-e2e-1",
                                            "decisionSource": "agent",
                                            "completedAtMs": 1000,
                                            "action": { "type": "execve", "command": ["git", "push"] },
                                            "review": {
                                                "status": "denied",
                                                "riskLevel": "high",
                                                "rationale": "Push requires approval"
                                            }
                                        }
                                    }),
                                )
                                .await;
                                send_json(
                                    &mut w,
                                    json!({
                                        "method": "turn/completed",
                                        "params": { "threadId": "codex-ov-thr", "turn": { "id": "t1", "status": "completed", "items": [], "error": null } }
                                    }),
                                )
                                .await;
                            }
                            "thread/approveGuardianDeniedAction" => {
                                *slot.lock().unwrap() = Some(msg["params"].clone());
                                send_json(&mut w, json!({ "id": msg["id"], "result": {} })).await;
                            }
                            _ => {}
                        }
                    }
                });
                let opts = nc_codex::SessionOptions {
                    cwd: req.cwd,
                    add_dirs: vec![],
                    model: req.model,
                    permission_mode: req.permission_mode,
                    resume_session_id: req.resume.then_some(req.session_id),
                    client_name: "nix3code".into(),
                    mcp_servers: req.mcp_servers,
                    externally_confined: false,
                };
                let (session, events) =
                    nc_codex::CodexSession::start(transport, opts, None).await?;
                Ok((Arc::new(session) as Arc<dyn AgentSession>, events))
            })
        }
        fn check_auth<'a>(
            &'a self,
            _: &'a Path,
            _: &'a [(String, String)],
        ) -> BoxFuture<'a, AgentResult<Option<AuthStatus>>> {
            Box::pin(async { Ok(None) })
        }
        fn start_login<'a>(
            &'a self,
            _: &'a Path,
            _: &'a [(String, String)],
        ) -> BoxFuture<'a, AgentResult<LoginHandle>> {
            Box::pin(async { Err(nc_agent::Error::Refused("fake".into())) })
        }
    }

    let providers: Vec<Arc<dyn Provider>> = vec![Arc::new(GuardianCodexProvider { override_slot })];
    let engine = Engine::open_with_providers(config(home.clone()), providers).unwrap();
    engine.set_confinement_mode(nc_server::ConfinementMode::Disabled);
    let account = engine
        .add_account_for("codex", "Codex", None, None)
        .unwrap();

    // Send initial message with a composer file attachment (materialized privately outside SQLite).
    let att = nc_protocol::wire::ops::Attachment {
        name: "../../notes.txt".into(),
        mime_type: "text/plain".into(),
        data_b64: base64::engine::general_purpose::STANDARD.encode(b"secret note content"),
    };
    let (thread, _) = engine
        .start_thread_with_attachments(
            &project,
            &[],
            &account,
            "gpt-5.4",
            "Check this file",
            &[att],
            false,
            Some("auto"),
        )
        .await
        .unwrap();

    let detail = wait_for(&engine, &thread, |d| {
        d.turns.len() == 1 && d.turns[0].status == TurnStatus::Completed
    })
    .await;

    // Attachment materialized under `<home>/attachments/<thread>/` with sanitized basename.
    let att_dir = home.join("attachments").join(&thread);
    let entries: Vec<_> = std::fs::read_dir(&att_dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .collect();
    assert_eq!(entries.len(), 1);
    assert!(
        entries[0]
            .file_name()
            .unwrap()
            .to_string_lossy()
            .ends_with("-notes.txt")
    );
    assert_eq!(std::fs::read(&entries[0]).unwrap(), b"secret note content");

    // Guardian denial item was recorded with is_error=true and guardianEvent payload.
    let review_item = detail
        .items
        .iter()
        .find(|i| {
            i.kind == ItemKind::ToolCall
                && i.tool.as_ref().is_some_and(|t| t.name == "AutoReview")
                && i.is_error
        })
        .expect("denied AutoReview item");
    assert!(
        review_item
            .tool
            .as_ref()
            .unwrap()
            .input
            .get("guardianEvent")
            .is_some()
    );

    // Invoke explicit owner override -> RPC reaches Codex and flips item to is_error=false.
    engine
        .override_guardian_denial(&thread, &review_item.id)
        .await
        .unwrap();
    let ov_params = captured_override.lock().unwrap().clone().unwrap();
    assert_eq!(ov_params["threadId"], "codex-ov-thr");
    assert_eq!(ov_params["event"]["id"], "rev-e2e-1");

    let updated = engine.thread(&thread).unwrap().unwrap();
    let updated_item = updated
        .items
        .iter()
        .find(|i| i.id == review_item.id)
        .unwrap();
    assert!(!updated_item.is_error);

    // Deleting the thread cleans up its private attachments directory.
    engine.delete_thread(&thread).await.unwrap();
    assert!(!att_dir.exists());

    engine.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}
