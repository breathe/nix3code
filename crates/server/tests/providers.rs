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
