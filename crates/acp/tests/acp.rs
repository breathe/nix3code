//! Integration tests for `nc-acp` against an in-memory fake ACP JSON-RPC 2.0 server.

use std::path::PathBuf;

use nc_acp::{AcpSession, SessionOptions, wire};
use nc_agent::{
    AgentSession, Block, Decision, DeltaKind, Event, McpServerConfig, Outcome, Transport,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

struct FakeAcp {
    rx: tokio::io::BufReader<tokio::io::DuplexStream>,
    tx: tokio::io::DuplexStream,
}

impl FakeAcp {
    fn new() -> (Transport, Self) {
        let (client_in, server_out) = tokio::io::duplex(64 * 1024);
        let (server_in, client_out) = tokio::io::duplex(64 * 1024);
        let transport = Transport {
            stdin: Box::new(client_in),
            stdout: Box::new(client_out),
            stderr: None,
            child: None,
        };
        (
            transport,
            Self {
                rx: BufReader::new(server_out),
                tx: server_in,
            },
        )
    }

    async fn read_msg(&mut self) -> Value {
        let mut line = String::new();
        let n = self.rx.read_line(&mut line).await.unwrap();
        assert!(n > 0, "unexpected EOF from client");
        serde_json::from_str(&line).unwrap()
    }

    async fn send_msg(&mut self, v: Value) {
        let s = format!("{v}\n");
        self.tx.write_all(s.as_bytes()).await.unwrap();
        self.tx.flush().await.unwrap();
    }
}

fn opts(resume: Option<&str>) -> SessionOptions {
    SessionOptions {
        cwd: PathBuf::from("/tmp/project"),
        add_dirs: vec![],
        model: "default".into(),
        permission_mode: "default".into(),
        resume_session_id: resume.map(str::to_owned),
        auth_method_id: Some("oauth-personal".into()),
        client_name: "nix3code".into(),
        mcp_servers: vec![McpServerConfig {
            name: "nix3code".into(),
            command: PathBuf::from("/nix/store/x-nix3code/bin/nix3code"),
            args: vec!["mcp-bridge".into()],
            env: vec![("NIX3CODE_MCP_CREDS".into(), "/tmp/run.json".into())],
        }],
    }
}

async fn collect_until_turn_end(rx: &mut mpsc::UnboundedReceiver<Event>) -> Vec<Event> {
    let mut out = Vec::new();
    while let Some(ev) = rx.recv().await {
        let done = matches!(ev, Event::TurnEnded(_) | Event::Exited { .. });
        out.push(ev);
        if done {
            break;
        }
    }
    out
}

#[tokio::test]
async fn handshake_streaming_tool_permission_and_turn_end() {
    let (transport, mut fake) = FakeAcp::new();
    let server = tokio::spawn(async move {
        // 1. initialize
        let init = fake.read_msg().await;
        assert_eq!(init["method"], "initialize");
        fake.send_msg(wire::response_ok(
            init["id"].clone(),
            json!({
                "protocolVersion": 1,
                "agentInfo": { "name": "Fake ACP", "version": "1.6.1" }
            }),
        ))
        .await;

        // 2. authenticate
        let auth = fake.read_msg().await;
        assert_eq!(auth["method"], "authenticate");
        assert_eq!(auth["params"]["methodId"], "oauth-personal");
        fake.send_msg(wire::response_ok(auth["id"].clone(), json!({})))
            .await;

        // 3. session/new
        let new_sess = fake.read_msg().await;
        assert_eq!(new_sess["method"], "session/new");
        assert_eq!(
            new_sess["params"]["mcpServers"],
            json!([{
                "name": "nix3code",
                "command": "/nix/store/x-nix3code/bin/nix3code",
                "args": ["mcp-bridge"],
                "env": [{ "name": "NIX3CODE_MCP_CREDS", "value": "/tmp/run.json" }]
            }])
        );
        fake.send_msg(wire::response_ok(
            new_sess["id"].clone(),
            json!({ "sessionId": "acp-sess-42" }),
        ))
        .await;
        let mode = fake.read_msg().await;
        assert_eq!(mode["method"], "session/set_mode");
        assert_eq!(
            mode["params"],
            json!({"sessionId": "acp-sess-42", "modeId": "default"})
        );
        fake.send_msg(wire::response_ok(mode["id"].clone(), json!({})))
            .await;

        // 4. session/prompt
        let prompt = fake.read_msg().await;
        assert_eq!(prompt["method"], "session/prompt");
        assert_eq!(prompt["params"]["sessionId"], "acp-sess-42");

        // Stream thinking + tool call + permission request + tool result + text
        fake.send_msg(wire::notification(
            "session/update",
            json!({
                "sessionId": "acp-sess-42",
                "update": {
                    "sessionUpdate": "agent_thought_chunk",
                    "content": { "type": "text", "text": "Checking files." }
                }
            }),
        ))
        .await;
        fake.send_msg(wire::notification(
            "session/update",
            json!({
                "sessionId": "acp-sess-42",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc-1",
                    "title": "Bash",
                    "kind": "execute",
                    "rawInput": { "command": "ls" }
                }
            }),
        ))
        .await;
        fake.send_msg(wire::request(
            99,
            "session/request_permission",
            json!({
                "sessionId": "acp-sess-42",
                "toolCall": {
                    "toolCallId": "tc-1",
                    "title": "Bash",
                    "rawInput": { "command": "ls" }
                },
                "options": [
                    { "optionId": "opt-allow", "kind": "allow_once", "name": "Allow once" },
                    { "optionId": "opt-deny", "kind": "reject_once", "name": "Deny" }
                ]
            }),
        ))
        .await;

        let perm_reply = fake.read_msg().await;
        assert_eq!(perm_reply["id"], 99);
        assert_eq!(perm_reply["result"]["outcome"]["outcome"], "selected");
        assert_eq!(perm_reply["result"]["outcome"]["optionId"], "opt-allow");

        fake.send_msg(wire::notification(
            "session/update",
            json!({
                "sessionId": "acp-sess-42",
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "tc-1",
                    "status": "completed",
                    "content": [{ "type": "content", "content": { "type": "text", "text": "README.md" } }]
                }
            }),
        ))
        .await;
        fake.send_msg(wire::notification(
            "session/update",
            json!({
                "sessionId": "acp-sess-42",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Hello " }
                }
            }),
        ))
        .await;
        fake.send_msg(wire::notification(
            "session/update",
            json!({
                "sessionId": "acp-sess-42",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "world!" }
                }
            }),
        ))
        .await;
        fake.send_msg(wire::response_ok(
            prompt["id"].clone(),
            json!({ "stopReason": "end_turn" }),
        ))
        .await;
    });

    let (session, mut rx) = AcpSession::start(transport, opts(None), None)
        .await
        .unwrap();
    assert_eq!(session.session_id(), "acp-sess-42");

    // First event is Init with the ACP-assigned session id.
    let init = rx.recv().await.unwrap();
    assert!(matches!(init, Event::Init { session_id, .. } if session_id == "acp-sess-42"));

    AgentSession::send(&session, "list files").await.unwrap();

    // Wait for permission request, then allow it.
    let mut seen_thinking = false;
    let mut seen_tool = false;
    let perm_id = loop {
        match rx.recv().await.unwrap() {
            Event::Delta {
                kind: DeltaKind::Thinking,
                text,
                ..
            } => {
                assert_eq!(text, "Checking files.");
                seen_thinking = true;
            }
            Event::BlockStarted {
                block: Block::ToolUse { id, name, .. },
                ..
            } => {
                assert_eq!(id, "tc-1");
                assert_eq!(name, "Bash");
                seen_tool = true;
            }
            Event::PermissionRequest(p) => break p.id,
            _ => {}
        }
    };
    assert!(seen_thinking && seen_tool);

    AgentSession::respond(
        &session,
        &perm_id,
        Decision::Allow {
            updated_input: None,
        },
    )
    .await
    .unwrap();

    let rest = collect_until_turn_end(&mut rx).await;
    assert!(rest.iter().any(|e| matches!(
        e,
        Event::ToolResult {
            tool_use_id,
            content,
            is_error: false,
            ..
        } if tool_use_id == "tc-1" && content == &Value::String("README.md".into())
    )));
    assert!(rest.iter().any(|e| matches!(
        e,
        Event::BlockDone {
            block: Block::Text { text },
            aborted: false,
            ..
        } if text == "Hello world!"
    )));
    assert!(matches!(
        rest.last(),
        Some(Event::TurnEnded(t)) if t.outcome == Outcome::Completed && t.session_id == "acp-sess-42"
    ));

    session.close().await;
    server.await.unwrap();
}

#[tokio::test]
async fn resume_falls_back_to_new_session_and_interrupt_cancels_turn() {
    let (transport, mut fake) = FakeAcp::new();
    let server = tokio::spawn(async move {
        let init = fake.read_msg().await;
        fake.send_msg(wire::response_ok(
            init["id"].clone(),
            json!({ "protocolVersion": 1 }),
        ))
        .await;
        let auth = fake.read_msg().await;
        fake.send_msg(wire::response_ok(auth["id"].clone(), json!({})))
            .await;

        // session/resume fails -> client falls back to session/new
        let resume = fake.read_msg().await;
        assert_eq!(resume["method"], "session/resume");
        assert_eq!(resume["params"]["sessionId"], "old-sess");
        fake.send_msg(wire::response_err(
            resume["id"].clone(),
            -32002,
            "session not found",
        ))
        .await;

        let new_sess = fake.read_msg().await;
        assert_eq!(new_sess["method"], "session/new");
        fake.send_msg(wire::response_ok(
            new_sess["id"].clone(),
            json!({ "sessionId": "fresh-sess" }),
        ))
        .await;
        let mode = fake.read_msg().await;
        assert_eq!(mode["method"], "session/set_mode");
        assert_eq!(
            mode["params"],
            json!({"sessionId": "fresh-sess", "modeId": "default"})
        );
        fake.send_msg(wire::response_ok(mode["id"].clone(), json!({})))
            .await;

        let prompt = fake.read_msg().await;
        assert_eq!(prompt["method"], "session/prompt");

        // Wait for session/cancel notification, then return cancelled.
        let cancel = fake.read_msg().await;
        assert_eq!(cancel["method"], "session/cancel");
        assert_eq!(cancel["params"]["sessionId"], "fresh-sess");
        fake.send_msg(wire::response_ok(
            prompt["id"].clone(),
            json!({ "stopReason": "cancelled" }),
        ))
        .await;
    });

    let (session, mut rx) = AcpSession::start(transport, opts(Some("old-sess")), None)
        .await
        .unwrap();
    assert_eq!(session.session_id(), "fresh-sess");
    let _ = rx.recv().await.unwrap(); // Init

    AgentSession::send(&session, "long task").await.unwrap();
    AgentSession::interrupt(&session).await.unwrap();

    let events = collect_until_turn_end(&mut rx).await;
    assert!(matches!(
        events.last(),
        Some(Event::TurnEnded(t)) if t.outcome == Outcome::Interrupted
    ));

    session.close().await;
    server.await.unwrap();
}

#[tokio::test]
async fn resume_applies_requested_mode_and_fails_closed_on_refusal() {
    for (requested, expected, refused) in [
        ("plan", "plan", false),
        ("acceptEdits", "accept-edits", false),
        ("default", "default", false),
        ("plan", "plan", true),
    ] {
        let (transport, mut fake) = FakeAcp::new();
        let server = tokio::spawn(async move {
            for method in ["initialize", "authenticate", "session/resume"] {
                let req = fake.read_msg().await;
                assert_eq!(req["method"], method);
                fake.send_msg(wire::response_ok(req["id"].clone(), json!({})))
                    .await;
            }
            let mode = fake.read_msg().await;
            assert_eq!(mode["method"], "session/set_mode");
            assert_eq!(
                mode["params"],
                json!({"sessionId":"saved", "modeId":expected})
            );
            let id = mode["id"].clone();
            fake.send_msg(if refused {
                wire::response_err(id, -32602, "mode refused")
            } else {
                wire::response_ok(id, json!({}))
            })
            .await;
        });
        let mut options = opts(Some("saved"));
        options.permission_mode = requested.into();
        let result = AcpSession::start(transport, options, None).await;
        server.await.unwrap();
        assert_eq!(result.is_err(), refused);
    }
}

#[tokio::test]
async fn auto_mode_uses_native_auto_and_falls_back_conservatively_when_unavailable() {
    // 1. Advertises "auto" -> sets "auto" cleanly, no fallback.
    {
        let (transport, mut fake) = FakeAcp::new();
        let server = tokio::spawn(async move {
            for method in ["initialize", "authenticate"] {
                let req = fake.read_msg().await;
                assert_eq!(req["method"], method);
                fake.send_msg(wire::response_ok(req["id"].clone(), json!({})))
                    .await;
            }
            let new = fake.read_msg().await;
            assert_eq!(new["method"], "session/new");
            fake.send_msg(wire::response_ok(
                new["id"].clone(),
                json!({
                    "sessionId": "s-auto",
                    "modes": {
                        "currentModeId": "default",
                        "availableModes": [
                            { "id": "default", "name": "Default" },
                            { "id": "auto", "name": "Auto" }
                        ]
                    }
                }),
            ))
            .await;
            let mode = fake.read_msg().await;
            assert_eq!(mode["method"], "session/set_mode");
            assert_eq!(mode["params"]["modeId"], "auto");
            fake.send_msg(wire::response_ok(mode["id"].clone(), json!({})))
                .await;
        });
        let mut options = opts(None);
        options.permission_mode = "auto".into();
        let (session, mut rx) = AcpSession::start(transport, options, None).await.unwrap();
        let mut saw_fallback = false;
        while let Ok(ev) = rx.try_recv() {
            if matches!(ev, Event::ModeFallback { .. }) {
                saw_fallback = true;
            }
        }
        assert!(!saw_fallback);
        session.close().await;
        server.await.unwrap();
    }

    // 2. Does NOT advertise "auto" -> sets "default" directly and emits ModeFallback.
    {
        let (transport, mut fake) = FakeAcp::new();
        let server = tokio::spawn(async move {
            for method in ["initialize", "authenticate"] {
                let req = fake.read_msg().await;
                assert_eq!(req["method"], method);
                fake.send_msg(wire::response_ok(req["id"].clone(), json!({})))
                    .await;
            }
            let new = fake.read_msg().await;
            fake.send_msg(wire::response_ok(
                new["id"].clone(),
                json!({
                    "sessionId": "s-no-auto",
                    "modes": {
                        "currentModeId": "default",
                        "availableModes": [
                            { "id": "default", "name": "Default" },
                            { "id": "plan", "name": "Plan" }
                        ]
                    }
                }),
            ))
            .await;
            let mode = fake.read_msg().await;
            assert_eq!(mode["method"], "session/set_mode");
            assert_eq!(mode["params"]["modeId"], "default");
            fake.send_msg(wire::response_ok(mode["id"].clone(), json!({})))
                .await;
        });
        let mut options = opts(None);
        options.permission_mode = "auto".into();
        let (session, mut rx) = AcpSession::start(transport, options, None).await.unwrap();
        let mut saw_fallback = false;
        while let Ok(ev) = rx.try_recv() {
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
        session.close().await;
        server.await.unwrap();
    }

    // 3. bypassPermissions fails closed when not advertised.
    {
        let (transport, mut fake) = FakeAcp::new();
        let server = tokio::spawn(async move {
            for method in ["initialize", "authenticate"] {
                let req = fake.read_msg().await;
                assert_eq!(req["method"], method);
                fake.send_msg(wire::response_ok(req["id"].clone(), json!({})))
                    .await;
            }
            let new = fake.read_msg().await;
            fake.send_msg(wire::response_ok(
                new["id"].clone(),
                json!({
                    "sessionId": "s-no-bypass",
                    "modes": {
                        "currentModeId": "default",
                        "availableModes": [
                            { "id": "default", "name": "Default" },
                            { "id": "auto", "name": "Auto" }
                        ]
                    }
                }),
            ))
            .await;
        });
        let mut options = opts(None);
        options.permission_mode = "bypassPermissions".into();
        let err = AcpSession::start(transport, options, None)
            .await
            .err()
            .expect("bypassPermissions should fail closed when unadvertised");
        assert!(err.to_string().contains("full-access/bypass"));
        server.await.unwrap();
    }
}
