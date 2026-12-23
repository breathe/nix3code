//! In-process scripted fake tests for `nc-codex` (`codex app-server --stdio`).

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nc_agent::{
    AgentSession, Block, Decision, DeltaKind, Event, McpServerConfig, Outcome, Transport,
};
use nc_codex::{CodexSession, SessionOptions};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

struct FakePeer {
    lines: tokio::io::Lines<BufReader<tokio::io::DuplexStream>>,
    out: tokio::io::DuplexStream,
}

impl FakePeer {
    fn pair() -> (Transport, Self) {
        let (client_in, server_in) = tokio::io::duplex(65536);
        let (server_out, client_out) = tokio::io::duplex(65536);
        let transport = Transport {
            stdin: Box::new(client_in),
            stdout: Box::new(client_out),
            stderr: None,
            child: None,
        };
        let peer = Self {
            lines: BufReader::new(server_in).lines(),
            out: server_out,
        };
        (transport, peer)
    }

    async fn recv(&mut self) -> Value {
        let line = tokio::time::timeout(Duration::from_secs(5), self.lines.next_line())
            .await
            .expect("peer recv timed out")
            .unwrap()
            .expect("peer stdin closed unexpectedly");
        serde_json::from_str(&line).unwrap()
    }

    async fn send(&mut self, msg: Value) {
        let mut s = serde_json::to_string(&msg).unwrap();
        s.push('\n');
        self.out.write_all(s.as_bytes()).await.unwrap();
        self.out.flush().await.unwrap();
    }

    async fn handshake(&mut self, thread_id: &str) -> Value {
        let init = self.recv().await;
        assert_eq!(init["method"], "initialize");
        self.send(json!({
            "id": init["id"],
            "result": {
                "userAgent": "codex-cli/0.179.0",
                "codexHome": "/tmp/codex-home",
                "platformFamily": "unix",
                "platformOs": "linux",
            }
        }))
        .await;

        let initialized = self.recv().await;
        assert_eq!(initialized["method"], "initialized");

        let start = self.recv().await;
        assert_eq!(start["method"], "thread/start");
        self.send(json!({
            "id": start["id"],
            "result": {
                "approvalPolicy": start["params"]["approvalPolicy"],
                "approvalsReviewer": start["params"]["approvalsReviewer"],
                "cwd": start["params"]["cwd"],
                "model": start["params"].get("model").cloned().unwrap_or(json!("gpt-5.4")),
                "modelProvider": "openai",
                "sandbox": start["params"]["sandbox"],
                "thread": { "id": thread_id },
            }
        }))
        .await;
        start
    }
}

fn default_opts() -> SessionOptions {
    SessionOptions {
        cwd: PathBuf::from("/tmp/repo"),
        add_dirs: vec![],
        model: "gpt-5.4".into(),
        permission_mode: "default".into(),
        resume_session_id: None,
        client_name: "nix3code".into(),
        mcp_servers: vec![],
        externally_confined: false,
    }
}

async fn next_event(rx: &mut mpsc::UnboundedReceiver<Event>) -> Event {
    tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("event timed out")
        .expect("event stream closed")
}

async fn collect_until_turn_end(rx: &mut mpsc::UnboundedReceiver<Event>) -> Vec<Event> {
    let mut out = Vec::new();
    loop {
        let ev = next_event(rx).await;
        let done = matches!(ev, Event::TurnEnded(_));
        out.push(ev);
        if done {
            return out;
        }
    }
}

#[tokio::test]
async fn handshake_streamed_text_and_command_approval_allow() {
    let (transport, mut peer) = FakePeer::pair();
    let mut opts = default_opts();
    opts.mcp_servers.push(McpServerConfig {
        name: "nix3code".into(),
        command: PathBuf::from("/nix/store/fake/bin/nix3code"),
        args: vec!["mcp-bridge".into()],
        env: vec![("NIX3CODE_MCP_CREDS".into(), "/tmp/creds.json".into())],
    });

    let captured_start = Arc::new(Mutex::new(None));
    let captured_approval_reply = Arc::new(Mutex::new(None));
    let start_slot = captured_start.clone();
    let reply_slot = captured_approval_reply.clone();

    let server = tokio::spawn(async move {
        let start = peer.handshake("thr-codex-1").await;
        *start_slot.lock().unwrap() = Some(start);

        let turn_req = peer.recv().await;
        assert_eq!(turn_req["method"], "turn/start");
        assert_eq!(turn_req["params"]["threadId"], "thr-codex-1");
        assert_eq!(turn_req["params"]["approvalsReviewer"], "user");
        assert_eq!(turn_req["params"]["approvalPolicy"], "untrusted");
        assert_eq!(turn_req["params"]["input"][0]["text"], "run tests");

        peer.send(json!({
            "id": turn_req["id"],
            "result": { "turn": { "id": "turn-1", "status": "inProgress" } }
        }))
        .await;
        peer.send(json!({
            "method": "turn/started",
            "params": { "threadId": "thr-codex-1", "turn": { "id": "turn-1", "status": "inProgress" } }
        }))
        .await;

        // Reasoning + streamed agent text
        peer.send(json!({
            "method": "item/reasoning/summaryTextDelta",
            "params": { "threadId": "thr-codex-1", "turnId": "turn-1", "itemId": "rsn-1", "summaryIndex": 0, "delta": "Checking workspace" }
        }))
        .await;
        peer.send(json!({
            "method": "item/completed",
            "params": {
                "threadId": "thr-codex-1",
                "turnId": "turn-1",
                "completedAtMs": 1000,
                "item": { "type": "reasoning", "id": "rsn-1", "summary": ["Checking workspace"], "content": [] }
            }
        }))
        .await;

        peer.send(json!({
            "method": "item/agentMessage/delta",
            "params": { "threadId": "thr-codex-1", "turnId": "turn-1", "itemId": "msg-1", "delta": "Running " }
        }))
        .await;
        peer.send(json!({
            "method": "item/agentMessage/delta",
            "params": { "threadId": "thr-codex-1", "turnId": "turn-1", "itemId": "msg-1", "delta": "cargo test." }
        }))
        .await;
        peer.send(json!({
            "method": "item/completed",
            "params": {
                "threadId": "thr-codex-1",
                "turnId": "turn-1",
                "completedAtMs": 1010,
                "item": { "type": "agentMessage", "id": "msg-1", "text": "Running cargo test." }
            }
        }))
        .await;

        // Command execution with explicit user approval request
        peer.send(json!({
            "method": "item/started",
            "params": {
                "threadId": "thr-codex-1",
                "turnId": "turn-1",
                "startedAtMs": 1020,
                "item": {
                    "type": "commandExecution",
                    "id": "cmd-1",
                    "command": "cargo test",
                    "cwd": "/tmp/repo",
                    "status": "inProgress"
                }
            }
        }))
        .await;
        peer.send(json!({
            "id": 9001,
            "method": "item/commandExecution/requestApproval",
            "params": {
                "threadId": "thr-codex-1",
                "turnId": "turn-1",
                "itemId": "cmd-1",
                "startedAtMs": 1021,
                "command": "cargo test",
                "cwd": "/tmp/repo",
                "reason": "Run workspace unit tests"
            }
        }))
        .await;

        let reply = peer.recv().await;
        *reply_slot.lock().unwrap() = Some(reply);

        peer.send(json!({
            "method": "item/commandExecution/outputDelta",
            "params": { "threadId": "thr-codex-1", "turnId": "turn-1", "itemId": "cmd-1", "delta": "ok. 4 passed\n" }
        }))
        .await;
        peer.send(json!({
            "method": "item/completed",
            "params": {
                "threadId": "thr-codex-1",
                "turnId": "turn-1",
                "completedAtMs": 1050,
                "item": {
                    "type": "commandExecution",
                    "id": "cmd-1",
                    "command": "cargo test",
                    "cwd": "/tmp/repo",
                    "status": "completed",
                    "exitCode": 0,
                    "aggregatedOutput": "ok. 4 passed\n"
                }
            }
        }))
        .await;

        peer.send(json!({
            "method": "turn/completed",
            "params": {
                "threadId": "thr-codex-1",
                "turn": { "id": "turn-1", "status": "completed", "durationMs": 50 }
            }
        }))
        .await;
    });

    let (session, mut rx) = CodexSession::start(transport, opts, None).await.unwrap();
    assert_eq!(session.session_id(), "thr-codex-1");

    // Verify fail-closed startup policy and MCP server wiring.
    let start_msg = captured_start.lock().unwrap().clone().unwrap();
    assert_eq!(start_msg["params"]["approvalPolicy"], "untrusted");
    assert_eq!(start_msg["params"]["approvalsReviewer"], "user");
    assert_eq!(start_msg["params"]["sandbox"], "workspace-write");
    assert_eq!(
        start_msg["params"]["config"]["mcp_servers"]["nix3code"]["command"],
        "/nix/store/fake/bin/nix3code"
    );

    match next_event(&mut rx).await {
        Event::Init {
            session_id,
            model,
            version,
            ..
        } => {
            assert_eq!(session_id, "thr-codex-1");
            assert_eq!(model.as_deref(), Some("gpt-5.4"));
            assert_eq!(version.as_deref(), Some("codex-cli/0.179.0"));
        }
        other => panic!("expected Init, got {other:?}"),
    }

    session.send("run tests").await.unwrap();

    let mut deltas = String::new();
    let mut saw_tool_result = false;
    let mut saw_turn_end = false;
    while !saw_turn_end {
        match next_event(&mut rx).await {
            Event::Delta {
                kind: DeltaKind::Text,
                text,
                ..
            } => deltas.push_str(&text),
            Event::PermissionRequest(req) => {
                assert_eq!(req.id, "9001");
                assert_eq!(req.tool_name, "Bash");
                assert_eq!(req.input["command"], "cargo test");
                assert_eq!(req.description.as_deref(), Some("Run workspace unit tests"));
                session
                    .respond(
                        &req.id,
                        Decision::Allow {
                            updated_input: None,
                        },
                    )
                    .await
                    .unwrap();
            }
            Event::ToolResult {
                tool_use_id,
                content,
                is_error,
                ..
            } => {
                assert_eq!(tool_use_id, "cmd-1");
                assert_eq!(content, json!("ok. 4 passed\n"));
                assert!(!is_error);
                saw_tool_result = true;
            }
            Event::TurnEnded(end) => {
                assert_eq!(end.outcome, Outcome::Completed);
                assert_eq!(end.result.as_deref(), Some("Running cargo test."));
                assert_eq!(end.duration_ms, Some(50));
                assert!(end.denials.is_empty());
                saw_turn_end = true;
            }
            _ => {}
        }
    }

    assert_eq!(deltas, "Running cargo test.");
    assert!(saw_tool_result);
    let reply = captured_approval_reply.lock().unwrap().clone().unwrap();
    assert_eq!(reply["id"], 9001);
    assert_eq!(reply["result"], json!({ "decision": "accept" }));

    session.close().await;
    server.await.unwrap();
}

#[tokio::test]
async fn command_approval_refusal_records_denial_and_supports_cancel() {
    let (transport, mut peer) = FakePeer::pair();
    let decisions = Arc::new(Mutex::new(Vec::new()));
    let decisions_slot = decisions.clone();

    let server = tokio::spawn(async move {
        peer.handshake("thr-refuse").await;

        // Turn 1: refuse without interrupt -> "decline", turn continues & completes
        let turn1 = peer.recv().await;
        peer.send(json!({
            "id": turn1["id"],
            "result": { "turn": { "id": "turn-1", "status": "inProgress" } }
        }))
        .await;
        peer.send(json!({
            "id": 77,
            "method": "item/commandExecution/requestApproval",
            "params": {
                "threadId": "thr-refuse",
                "turnId": "turn-1",
                "itemId": "cmd-bad",
                "startedAtMs": 2000,
                "command": "rm -rf /tmp/x"
            }
        }))
        .await;
        let r1 = peer.recv().await;
        decisions_slot
            .lock()
            .unwrap()
            .push(r1["result"]["decision"].clone());
        peer.send(json!({
            "method": "item/completed",
            "params": {
                "threadId": "thr-refuse",
                "turnId": "turn-1",
                "completedAtMs": 2005,
                "item": {
                    "type": "commandExecution",
                    "id": "cmd-bad",
                    "command": "rm -rf /tmp/x",
                    "status": "declined"
                }
            }
        }))
        .await;
        peer.send(json!({
            "method": "turn/completed",
            "params": { "threadId": "thr-refuse", "turn": { "id": "turn-1", "status": "completed" } }
        }))
        .await;

        // Turn 2: refuse with interrupt -> "cancel", turn ends interrupted
        let turn2 = peer.recv().await;
        peer.send(json!({
            "id": turn2["id"],
            "result": { "turn": { "id": "turn-2", "status": "inProgress" } }
        }))
        .await;
        peer.send(json!({
            "id": 78,
            "method": "item/fileChange/requestApproval",
            "params": {
                "threadId": "thr-refuse",
                "turnId": "turn-2",
                "itemId": "edit-bad",
                "startedAtMs": 2010,
                "grantRoot": "/etc"
            }
        }))
        .await;
        let r2 = peer.recv().await;
        decisions_slot
            .lock()
            .unwrap()
            .push(r2["result"]["decision"].clone());
        peer.send(json!({
            "method": "turn/completed",
            "params": { "threadId": "thr-refuse", "turn": { "id": "turn-2", "status": "interrupted" } }
        }))
        .await;
    });

    let (session, mut rx) = CodexSession::start(transport, default_opts(), None)
        .await
        .unwrap();
    let _ = next_event(&mut rx).await; // Init

    // Turn 1: decline without interrupting
    session.send("delete tmp").await.unwrap();
    let mut saw_error_result = false;
    loop {
        match next_event(&mut rx).await {
            Event::PermissionRequest(req) => {
                session
                    .respond(
                        &req.id,
                        Decision::Deny {
                            message: "do not delete".into(),
                            interrupt: false,
                        },
                    )
                    .await
                    .unwrap();
            }
            Event::ToolResult { is_error, .. } => {
                assert!(is_error);
                saw_error_result = true;
            }
            Event::TurnEnded(end) => {
                assert_eq!(end.outcome, Outcome::Completed);
                assert_eq!(end.denials.len(), 1);
                assert_eq!(end.denials[0]["tool"], "Bash");
                assert_eq!(end.denials[0]["reason"], "do not delete");
                break;
            }
            _ => {}
        }
    }
    assert!(saw_error_result);

    // Turn 2: cancel with interrupt
    session.send("edit /etc").await.unwrap();
    loop {
        match next_event(&mut rx).await {
            Event::PermissionRequest(req) => {
                assert_eq!(req.tool_name, "Edit");
                session
                    .respond(
                        &req.id,
                        Decision::Deny {
                            message: "stop now".into(),
                            interrupt: true,
                        },
                    )
                    .await
                    .unwrap();
            }
            Event::TurnEnded(end) => {
                assert_eq!(end.outcome, Outcome::Interrupted);
                assert_eq!(end.denials.len(), 1);
                break;
            }
            _ => {}
        }
    }

    assert_eq!(
        *decisions.lock().unwrap(),
        vec![json!("decline"), json!("cancel")]
    );
    session.close().await;
    server.await.unwrap();
}

#[tokio::test]
async fn interrupt_sends_turn_interrupt_and_aborts_open_block() {
    let (transport, mut peer) = FakePeer::pair();
    let server = tokio::spawn(async move {
        peer.handshake("thr-int").await;
        let turn = peer.recv().await;
        peer.send(json!({
            "id": turn["id"],
            "result": { "turn": { "id": "turn-42", "status": "inProgress" } }
        }))
        .await;
        peer.send(json!({
            "method": "item/agentMessage/delta",
            "params": { "threadId": "thr-int", "turnId": "turn-42", "itemId": "m1", "delta": "Partial answer" }
        }))
        .await;

        let intr = peer.recv().await;
        assert_eq!(intr["method"], "turn/interrupt");
        assert_eq!(intr["params"]["threadId"], "thr-int");
        assert_eq!(intr["params"]["turnId"], "turn-42");
        peer.send(json!({ "id": intr["id"], "result": {} })).await;
        peer.send(json!({
            "method": "turn/completed",
            "params": { "threadId": "thr-int", "turn": { "id": "turn-42", "status": "interrupted" } }
        }))
        .await;
    });

    let (session, mut rx) = CodexSession::start(transport, default_opts(), None)
        .await
        .unwrap();
    let _ = next_event(&mut rx).await; // Init

    session.send("long task").await.unwrap();
    loop {
        if matches!(next_event(&mut rx).await, Event::Delta { .. }) {
            break;
        }
    }

    session.interrupt().await.unwrap();
    let mut saw_aborted_block = false;
    loop {
        match next_event(&mut rx).await {
            Event::BlockDone {
                block: Block::Text { text },
                aborted,
                ..
            } => {
                assert_eq!(text, "Partial answer");
                assert!(aborted);
                saw_aborted_block = true;
            }
            Event::TurnEnded(end) => {
                assert_eq!(end.outcome, Outcome::Interrupted);
                assert_eq!(end.result.as_deref(), Some("Partial answer"));
                break;
            }
            _ => {}
        }
    }
    assert!(saw_aborted_block);
    session.close().await;
    server.await.unwrap();
}

#[tokio::test]
async fn process_dying_mid_turn_withdraws_approval_and_fails_turn() {
    let (transport, mut peer) = FakePeer::pair();
    let server = tokio::spawn(async move {
        peer.handshake("thr-crash").await;
        let turn = peer.recv().await;
        peer.send(json!({
            "id": turn["id"],
            "result": { "turn": { "id": "turn-crash", "status": "inProgress" } }
        }))
        .await;
        peer.send(json!({
            "method": "item/agentMessage/delta",
            "params": { "threadId": "thr-crash", "turnId": "turn-crash", "itemId": "m1", "delta": "Before crash" }
        }))
        .await;
        peer.send(json!({
            "id": 555,
            "method": "item/commandExecution/requestApproval",
            "params": {
                "threadId": "thr-crash",
                "turnId": "turn-crash",
                "itemId": "cmd-crash",
                "startedAtMs": 3000,
                "command": "echo hi"
            }
        }))
        .await;
        // Simulate abrupt child crash by dropping stdout without completing the turn.
        tokio::time::sleep(Duration::from_millis(20)).await;
        drop(peer);
    });

    let (session, mut rx) = CodexSession::start(transport, default_opts(), None)
        .await
        .unwrap();
    let _ = next_event(&mut rx).await; // Init

    session.send("crash mid-turn").await.unwrap();

    let mut saw_perm = false;
    let mut saw_withdrawn = false;
    let mut saw_aborted = false;
    let mut saw_failed = false;
    let mut saw_exited = false;
    while !saw_exited {
        match next_event(&mut rx).await {
            Event::PermissionRequest(req) => {
                assert_eq!(req.id, "555");
                saw_perm = true;
            }
            Event::PermissionWithdrawn { id } => {
                assert_eq!(id, "555");
                saw_withdrawn = true;
            }
            Event::BlockDone {
                block: Block::Text { text },
                aborted,
                ..
            } => {
                assert_eq!(text, "Before crash");
                assert!(aborted);
                saw_aborted = true;
            }
            Event::TurnEnded(end) => {
                assert_eq!(end.outcome, Outcome::Failed);
                assert_eq!(end.result.as_deref(), Some("Before crash"));
                assert!(end.errors.iter().any(|e| e.contains("mid-turn")));
                saw_failed = true;
            }
            Event::Exited { .. } => {
                saw_exited = true;
            }
            _ => {}
        }
    }

    assert!(saw_perm);
    assert!(saw_withdrawn);
    assert!(saw_aborted);
    assert!(saw_failed);
    server.await.unwrap();
}

#[tokio::test]
async fn resume_falls_back_to_thread_start_and_probe_auth_reads_account() {
    // 1. Resume fallback
    let (transport, mut peer) = FakePeer::pair();
    let server = tokio::spawn(async move {
        let init = peer.recv().await;
        peer.send(json!({
            "id": init["id"],
            "result": { "userAgent": "codex/0.179.0", "codexHome": "/tmp", "platformFamily": "unix", "platformOs": "linux" }
        }))
        .await;
        let _ = peer.recv().await; // initialized
        let resume = peer.recv().await;
        assert_eq!(resume["method"], "thread/resume");
        assert_eq!(resume["params"]["threadId"], "missing-id");
        peer.send(json!({
            "id": resume["id"],
            "error": { "code": -32004, "message": "thread not found" }
        }))
        .await;
        let start = peer.recv().await;
        assert_eq!(start["method"], "thread/start");
        assert_eq!(start["params"]["sandbox"], "read-only");
        assert_eq!(start["params"]["approvalPolicy"], "untrusted");
        peer.send(json!({
            "id": start["id"],
            "result": {
                "approvalPolicy": "untrusted",
                "approvalsReviewer": "user",
                "cwd": "/tmp/repo",
                "model": "gpt-5.4",
                "modelProvider": "openai",
                "sandbox": "read-only",
                "thread": { "id": "fresh-id" }
            }
        }))
        .await;
    });

    let mut opts = default_opts();
    opts.resume_session_id = Some("missing-id".into());
    opts.permission_mode = "plan".into();
    let (session, _rx) = CodexSession::start(transport, opts, None).await.unwrap();
    assert_eq!(session.session_id(), "fresh-id");
    session.close().await;
    server.await.unwrap();

    // 2. probe_auth (signed in with email, and signed out)
    for (account, expected_signed_in, expected_email) in [
        (
            json!({ "type": "chatgpt", "email": "alice@example.com", "planType": "plus" }),
            true,
            Some("alice@example.com"),
        ),
        (Value::Null, false, None),
    ] {
        let (transport, mut peer) = FakePeer::pair();
        let probe = tokio::spawn(async move {
            let init = peer.recv().await;
            peer.send(json!({
                "id": init["id"],
                "result": { "userAgent": "codex/0.179.0", "codexHome": "/tmp", "platformFamily": "unix", "platformOs": "linux" }
            }))
            .await;
            let _ = peer.recv().await; // initialized
            let acc = peer.recv().await;
            assert_eq!(acc["method"], "account/read");
            peer.send(json!({
                "id": acc["id"],
                "result": { "account": account, "requiresOpenaiAuth": true }
            }))
            .await;
        });
        let status = CodexSession::probe_auth(transport, "nix3code")
            .await
            .unwrap();
        assert_eq!(status.signed_in, expected_signed_in);
        assert_eq!(status.email.as_deref(), expected_email);
        probe.await.unwrap();
    }
}

#[tokio::test]
async fn auto_mode_uses_auto_review_and_preserves_guardian_decisions_and_denials() {
    let (transport, mut peer) = FakePeer::pair();
    let server = tokio::spawn(async move {
        let init = peer.recv().await;
        peer.send(json!({
            "id": init["id"],
            "result": { "userAgent": "codex/0.179.0", "codexHome": "/tmp", "platformFamily": "unix", "platformOs": "linux" }
        }))
        .await;
        let _ = peer.recv().await; // initialized

        let start = peer.recv().await;
        assert_eq!(start["method"], "thread/start");
        assert_eq!(start["params"]["approvalPolicy"], "on-request");
        assert_eq!(start["params"]["sandbox"], "workspace-write");
        assert_eq!(start["params"]["approvalsReviewer"], "auto_review");
        peer.send(json!({
            "id": start["id"],
            "result": {
                "approvalPolicy": "on-request",
                "approvalsReviewer": "auto_review",
                "cwd": "/tmp/repo",
                "model": "gpt-5.4",
                "modelProvider": "openai",
                "sandbox": "workspace-write",
                "thread": { "id": "auto-thread-1" }
            }
        }))
        .await;

        let turn = peer.recv().await;
        assert_eq!(turn["method"], "turn/start");
        assert_eq!(turn["params"]["approvalPolicy"], "on-request");
        assert_eq!(turn["params"]["approvalsReviewer"], "auto_review");
        peer.send(json!({
            "id": turn["id"],
            "result": { "turn": { "id": "t1", "status": "inProgress", "items": [], "error": null } }
        }))
        .await;

        // Guardian approves one command and denies a risky push.
        peer.send(json!({
            "method": "item/autoApprovalReview/completed",
            "params": {
                "threadId": "auto-thread-1",
                "turnId": "t1",
                "reviewId": "r1",
                "startedAtMs": 100,
                "completedAtMs": 150,
                "decisionSource": "agent",
                "action": { "type": "command", "command": "cargo test", "cwd": "/tmp/repo", "source": "shell" },
                "review": { "status": "approved", "riskLevel": "low", "rationale": "read-only test run" }
            }
        }))
        .await;
        peer.send(json!({
            "method": "item/autoApprovalReview/completed",
            "params": {
                "threadId": "auto-thread-1",
                "turnId": "t1",
                "reviewId": "r2",
                "startedAtMs": 200,
                "completedAtMs": 250,
                "decisionSource": "agent",
                "action": { "type": "command", "command": "git push --force", "cwd": "/tmp/repo", "source": "shell" },
                "review": { "status": "denied", "riskLevel": "high", "rationale": "force push rewrites shared history" }
            }
        }))
        .await;
        peer.send(json!({
            "method": "turn/completed",
            "params": {
                "threadId": "auto-thread-1",
                "turn": { "id": "t1", "status": "completed", "items": [], "error": null }
            }
        }))
        .await;
    });

    let mut opts = default_opts();
    opts.permission_mode = "auto".into();
    let (session, mut rx) = CodexSession::start(transport, opts, None).await.unwrap();
    session.send("test and push").await.unwrap();

    let events = collect_until_turn_end(&mut rx).await;
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, Event::ModeFallback { .. }))
    );

    let review_results: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            Event::ToolResult {
                tool_use_id,
                is_error,
                ..
            } if tool_use_id.starts_with("auto_review_") => Some((tool_use_id.as_str(), *is_error)),
            _ => None,
        })
        .collect();
    assert_eq!(
        review_results,
        vec![("auto_review_r1", false), ("auto_review_r2", true)]
    );

    let Some(Event::TurnEnded(end)) = events.last() else {
        panic!("expected TurnEnded");
    };
    assert_eq!(end.denials.len(), 1);
    assert_eq!(end.denials[0]["reviewId"], "r2");
    assert_eq!(end.denials[0]["status"], "denied");

    session.close().await;
    server.await.unwrap();
}

#[tokio::test]
async fn auto_mode_falls_back_conservatively_when_codex_downgrades_or_refuses_auto_review() {
    // Case 1: Codex silently downgrades approvalsReviewer to "user" in thread/start reply.
    {
        let (transport, mut peer) = FakePeer::pair();
        let server = tokio::spawn(async move {
            let init = peer.recv().await;
            peer.send(json!({ "id": init["id"], "result": { "userAgent": "codex/0.179.0" } }))
                .await;
            let _ = peer.recv().await; // initialized
            let start = peer.recv().await;
            assert_eq!(start["params"]["approvalsReviewer"], "auto_review");
            peer.send(json!({
                "id": start["id"],
                "result": {
                    "approvalPolicy": "on-request",
                    "approvalsReviewer": "user",
                    "cwd": "/tmp/repo",
                    "model": "gpt-5.4",
                    "modelProvider": "openai",
                    "sandbox": "workspace-write",
                    "thread": { "id": "downgraded-1" }
                }
            }))
            .await;

            // Subsequent turn/start must use conservative default ("untrusted" + "user").
            let turn = peer.recv().await;
            assert_eq!(turn["method"], "turn/start");
            assert_eq!(turn["params"]["approvalPolicy"], "untrusted");
            assert_eq!(turn["params"]["approvalsReviewer"], "user");
            peer.send(json!({
                "id": turn["id"],
                "result": { "turn": { "id": "t1", "status": "inProgress", "items": [], "error": null } }
            }))
            .await;
            peer.send(json!({
                "method": "turn/completed",
                "params": { "threadId": "downgraded-1", "turn": { "id": "t1", "status": "completed", "items": [], "error": null } }
            }))
            .await;
        });

        let mut opts = default_opts();
        opts.permission_mode = "auto".into();
        let (session, mut rx) = CodexSession::start(transport, opts, None).await.unwrap();
        session.send("hi").await.unwrap();
        let events = collect_until_turn_end(&mut rx).await;
        assert!(events.iter().any(|e| matches!(
            e,
            Event::ModeFallback { requested, effective, .. }
            if requested == "auto" && effective == "default"
        )));
        session.close().await;
        server.await.unwrap();
    }

    // Case 2: Codex returns an RPC error on thread/start with auto_review -> retries with user.
    {
        let (transport, mut peer) = FakePeer::pair();
        let server = tokio::spawn(async move {
            let init = peer.recv().await;
            peer.send(json!({ "id": init["id"], "result": { "userAgent": "codex/0.179.0" } }))
                .await;
            let _ = peer.recv().await; // initialized
            let start1 = peer.recv().await;
            assert_eq!(start1["params"]["approvalsReviewer"], "auto_review");
            peer.send(json!({
                "id": start1["id"],
                "error": { "code": -32602, "message": "auto_review unavailable for account" }
            }))
            .await;
            let start2 = peer.recv().await;
            assert_eq!(start2["method"], "thread/start");
            assert_eq!(start2["params"]["approvalPolicy"], "untrusted");
            assert_eq!(start2["params"]["approvalsReviewer"], "user");
            peer.send(json!({
                "id": start2["id"],
                "result": {
                    "approvalPolicy": "untrusted",
                    "approvalsReviewer": "user",
                    "cwd": "/tmp/repo",
                    "model": "gpt-5.4",
                    "modelProvider": "openai",
                    "sandbox": "workspace-write",
                    "thread": { "id": "fallback-2" }
                }
            }))
            .await;
        });

        let mut opts = default_opts();
        opts.permission_mode = "auto".into();
        let (session, mut rx) = CodexSession::start(transport, opts, None).await.unwrap();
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

    // Case 3: Codex omits approvalsReviewer entirely -> fail closed to conservative default.
    {
        let (transport, mut peer) = FakePeer::pair();
        let server = tokio::spawn(async move {
            let init = peer.recv().await;
            peer.send(json!({ "id": init["id"], "result": { "userAgent": "codex/0.179.0" } }))
                .await;
            let _ = peer.recv().await; // initialized
            let start = peer.recv().await;
            assert_eq!(start["params"]["approvalsReviewer"], "auto_review");
            peer.send(json!({
                "id": start["id"],
                "result": {
                    "approvalPolicy": "on-request",
                    "cwd": "/tmp/repo",
                    "model": "gpt-5.4",
                    "sandbox": "workspace-write",
                    "thread": { "id": "omitted-reviewer-3" }
                }
            }))
            .await;

            // Next turn must downgrade to conservative "untrusted" + "user".
            let turn = peer.recv().await;
            assert_eq!(turn["method"], "turn/start");
            assert_eq!(turn["params"]["approvalPolicy"], "untrusted");
            assert_eq!(turn["params"]["approvalsReviewer"], "user");
            peer.send(json!({
                "id": turn["id"],
                "result": { "turn": { "id": "t3", "status": "inProgress", "items": [], "error": null } }
            }))
            .await;
            peer.send(json!({
                "method": "turn/completed",
                "params": { "threadId": "omitted-reviewer-3", "turn": { "id": "t3", "status": "completed", "items": [], "error": null } }
            }))
            .await;
        });

        let mut opts = default_opts();
        opts.permission_mode = "auto".into();
        let (session, mut rx) = CodexSession::start(transport, opts, None).await.unwrap();
        session.send("hi").await.unwrap();
        let events = collect_until_turn_end(&mut rx).await;
        assert!(events.iter().any(|e| matches!(
            e,
            Event::ModeFallback { requested, effective, reason }
            if requested == "auto" && effective == "default" && reason.contains("omitted")
        )));
        session.close().await;
        server.await.unwrap();
    }
}

#[tokio::test]
async fn approve_guardian_denied_action_sends_rpc_with_guardian_event() {
    let (transport, mut peer) = FakePeer::pair();
    let captured_override = Arc::new(Mutex::new(None::<Value>));
    let slot = captured_override.clone();

    let server = tokio::spawn(async move {
        let init = peer.recv().await;
        peer.send(json!({ "id": init["id"], "result": { "userAgent": "codex/0.179.0" } }))
            .await;
        let _ = peer.recv().await; // initialized
        let start = peer.recv().await;
        peer.send(json!({
            "id": start["id"],
            "result": {
                "approvalPolicy": "on-request",
                "approvalsReviewer": "auto_review",
                "cwd": "/tmp/repo",
                "model": "gpt-5.4",
                "sandbox": "workspace-write",
                "thread": { "id": "thr-override-1" }
            }
        }))
        .await;

        let turn = peer.recv().await;
        peer.send(json!({
            "id": turn["id"],
            "result": { "turn": { "id": "t1", "status": "inProgress", "items": [], "error": null } }
        }))
        .await;
        peer.send(json!({
            "method": "item/autoApprovalReview/completed",
            "params": {
                "threadId": "thr-override-1",
                "turnId": "t1",
                "reviewId": "rev-deny-42",
                "targetItemId": "cmd-42",
                "decisionSource": "agent",
                "completedAtMs": 1234,
                "action": { "type": "execve", "command": ["git", "push"] },
                "review": {
                    "status": "denied",
                    "riskLevel": "high",
                    "rationale": "Push requires explicit user confirmation"
                }
            }
        }))
        .await;
        peer.send(json!({
            "method": "turn/completed",
            "params": { "threadId": "thr-override-1", "turn": { "id": "t1", "status": "completed", "items": [], "error": null } }
        }))
        .await;

        // Expect explicit human override RPC.
        let ov = peer.recv().await;
        assert_eq!(ov["method"], "thread/approveGuardianDeniedAction");
        *slot.lock().unwrap() = Some(ov["params"].clone());
        peer.send(json!({ "id": ov["id"], "result": {} })).await;
    });

    let mut opts = default_opts();
    opts.permission_mode = "auto".into();
    let (session, mut rx) = CodexSession::start(transport, opts, None).await.unwrap();
    session.send("push changes").await.unwrap();
    let events = collect_until_turn_end(&mut rx).await;

    let guardian_event = events
        .iter()
        .find_map(|e| match e {
            Event::BlockDone {
                block: Block::ToolUse { name, input, .. },
                ..
            } if name == "AutoReview" => input.get("guardianEvent").cloned(),
            _ => None,
        })
        .expect("AutoReview denial carries guardianEvent payload");
    assert_eq!(guardian_event["id"], "rev-deny-42");

    session
        .approve_guardian_denied_action(guardian_event.clone())
        .await
        .unwrap();

    let params = captured_override.lock().unwrap().clone().unwrap();
    assert_eq!(params["threadId"], "thr-override-1");
    assert_eq!(params["event"]["id"], "rev-deny-42");

    session.close().await;
    server.await.unwrap();
}

#[tokio::test]
async fn externally_confined_codex_sends_external_sandbox_policy_on_turns() {
    let (transport, mut peer) = FakePeer::pair();
    let captured_turn: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
    let slot = captured_turn.clone();

    let server = tokio::spawn(async move {
        let start = peer.handshake("thr-ext-sb").await;
        assert_eq!(start["params"]["approvalsReviewer"], "auto_review");
        assert_eq!(start["params"]["approvalPolicy"], "on-request");

        let turn = peer.recv().await;
        assert_eq!(turn["method"], "turn/start");
        *slot.lock().unwrap() = Some(turn["params"].clone());
        peer.send(json!({
            "id": turn["id"],
            "result": { "turn": { "id": "t1", "status": "inProgress", "items": [], "error": null } }
        }))
        .await;
        peer.send(json!({
            "method": "turn/completed",
            "params": { "threadId": "thr-ext-sb", "turn": { "id": "t1", "status": "completed", "items": [], "error": null } }
        }))
        .await;
    });

    let mut opts = default_opts();
    opts.permission_mode = "auto".into();
    opts.externally_confined = true;
    let (session, mut rx) = CodexSession::start(transport, opts, None).await.unwrap();
    session.send("run cargo check").await.unwrap();
    let _ = collect_until_turn_end(&mut rx).await;

    let params = captured_turn.lock().unwrap().clone().unwrap();
    assert_eq!(params["sandboxPolicy"]["type"], "externalSandbox");
    assert_eq!(params["sandboxPolicy"]["networkAccess"], "enabled");
    assert_eq!(params["approvalsReviewer"], "auto_review");

    session.close().await;
    server.await.unwrap();
}
