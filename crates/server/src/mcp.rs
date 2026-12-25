//! Local authenticated MCP (Model Context Protocol) JSON-RPC 2.0 endpoint (`POST /v1/mcp`).
//!
//! Uses nix3code's single trust model (`nc-trust`): every request carries a short-lived,
//! thread-attenuated Biscuit token (`AGENT_OPERATIONS`) and a fresh ECDSA P-256 possession
//! signature over `POST /v1/mcp` + the exact request body.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use nc_protocol::wire::header;
use nc_trust::{Operation, Peer, Proof, unix_now};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::listener::Server;

pub const MCP_PATH: &str = "/v1/mcp";
pub const MCP_METHOD: &str = "POST";
/// Header naming the caller's thread id; verified cryptographically against the Biscuit token's
/// `Restriction::Thread(...)` on every request.
pub const THREAD_HEADER: &str = "x-nc-thread";
/// Default user wait timeout for `request_secret`.
const SECRET_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Debug, Deserialize)]
struct JsonRpcRequest {
    #[allow(dead_code)]
    jsonrpc: Option<String>,
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Debug, Serialize)]
struct JsonRpcResponse {
    jsonrpc: &'static str,
    id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<JsonRpcError>,
}

#[derive(Debug, Serialize)]
struct JsonRpcError {
    code: i64,
    message: String,
}

fn rpc_ok(id: Value, result: Value) -> Response {
    let body = serde_json::to_string(&JsonRpcResponse {
        jsonrpc: "2.0",
        id,
        result: Some(result),
        error: None,
    })
    .expect("json-rpc response serializes");
    (
        StatusCode::OK,
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        body,
    )
        .into_response()
}

fn rpc_err(id: Value, code: i64, message: impl Into<String>) -> Response {
    let body = serde_json::to_string(&JsonRpcResponse {
        jsonrpc: "2.0",
        id,
        result: None,
        error: Some(JsonRpcError {
            code,
            message: message.into(),
        }),
    })
    .expect("json-rpc error serializes");
    (
        StatusCode::OK,
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        body,
    )
        .into_response()
}

fn tool_result(payload: Value, is_error: bool) -> Value {
    json!({
        "content": [{
            "type": "text",
            "text": serde_json::to_string(&payload).unwrap_or_default(),
        }],
        "structuredContent": payload,
        "isError": is_error,
    })
}

fn mcp_operation_for(method: &str, params: &Value) -> Result<&'static str, String> {
    match method {
        "shell/refresh" => Ok("mcp.shell.refresh"),
        "initialize" | "notifications/initialized" | "tools/list" => Ok("mcp.initialize"),
        "tools/call" => {
            let name = params["name"]
                .as_str()
                .ok_or_else(|| "missing tool name".to_owned())?;
            match name {
                "thread_list" => Ok("mcp.thread.list"),
                "thread_search" => Ok("mcp.thread.search"),
                "thread_read" => Ok("mcp.thread.read"),
                "thread_send" => Ok("mcp.thread.send"),
                "thread_set_title" => Ok("mcp.thread.title"),
                "delegate_task" => Ok("mcp.delegate"),
                "task_status" => Ok("mcp.task.status"),
                "task_cancel" => Ok("mcp.task.cancel"),
                "request_secret" => Ok("mcp.secret.request"),
                "provable_prove" => Ok("mcp.provable.prove"),
                "provable_admit" => Ok("mcp.provable.admit"),
                "provable_admission_status" => Ok("mcp.provable.admission.status"),
                "provable_admission_cancel" => Ok("mcp.provable.admission.cancel"),
                other => Err(format!("unknown MCP tool {other}")),
            }
        }
        other => Err(format!("unknown MCP method {other}")),
    }
}

pub(crate) async fn handle(
    State(server): State<Arc<Server>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let h = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    };
    let Some(token) = h(header::TOKEN) else {
        return (StatusCode::UNAUTHORIZED, "missing token").into_response();
    };
    let Some(proof) = (|| {
        let key = hex::decode(h(header::KEY)?).ok()?;
        let ts = h(header::TS)?.parse().ok()?;
        let nonce: [u8; 16] = hex::decode(h(header::NONCE)?).ok()?.try_into().ok()?;
        let sig = B64.decode(h(header::SIG)?).ok()?;
        Some(Proof {
            key,
            ts,
            nonce,
            sig,
        })
    })() else {
        return (
            StatusCode::UNAUTHORIZED,
            "missing or malformed proof headers",
        )
            .into_response();
    };

    // Localhost agents run on the server host as the server owner; tailnet peers use whois.
    let peer = if addr.ip().is_loopback() {
        Peer {
            node: "localhost".into(),
            user: Some(server.owner.clone()),
            tags: vec![],
        }
    } else {
        match server.identify.whois(addr).await {
            Ok(p) => p,
            Err(e) => {
                return (StatusCode::UNAUTHORIZED, format!("not a tailnet peer: {e}"))
                    .into_response();
            }
        }
    };

    let req: JsonRpcRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => return rpc_err(Value::Null, -32700, format!("parse error: {e}")),
    };
    let id = req.id.clone().unwrap_or(Value::Null);

    let op_name = match mcp_operation_for(&req.method, &req.params) {
        Ok(op) => op,
        Err(msg) => return rpc_err(id, -32601, msg),
    };
    let caller_thread = h(THREAD_HEADER);
    let op = Operation {
        name: op_name.into(),
        thread: caller_thread.clone(),
    };
    let mut ops = vec![op];
    if op_name == "mcp.thread.send" && req.params["arguments"]["notify_on_completion"] == true {
        ops.push(Operation {
            name: "mcp.thread.read".into(),
            thread: caller_thread.clone(),
        });
    }
    if let Err(e) = server.authorize_request(
        &token,
        &proof,
        MCP_METHOD,
        MCP_PATH,
        &body,
        &peer,
        &ops,
        unix_now(),
    ) {
        return (StatusCode::UNAUTHORIZED, e.to_string()).into_response();
    }

    match req.method.as_str() {
        "shell/refresh" => {
            let Some(thread) = caller_thread else {
                return StatusCode::UNAUTHORIZED.into_response();
            };
            let Some(last) = req.params["last"].as_bool() else {
                return rpc_err(id, -32602, "missing last");
            };
            match server.engine.command_shell(&thread, last).await {
                Ok(vars) => rpc_ok(id, json!(vars)),
                Err(msg) => rpc_err(id, -32000, msg),
            }
        }
        "initialize" => rpc_ok(
            id,
            json!({
                "protocolVersion": "2025-03-26",
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "nix3code", "version": env!("CARGO_PKG_VERSION") },
            }),
        ),
        "notifications/initialized" => StatusCode::ACCEPTED.into_response(),
        "tools/list" => rpc_ok(id, json!({ "tools": tool_definitions() })),
        "tools/call" => {
            let Some(caller_thread) = caller_thread else {
                return (StatusCode::UNAUTHORIZED, "missing x-nc-thread").into_response();
            };
            let name = req.params["name"].as_str().unwrap_or_default();
            let args = req
                .params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            match dispatch_tool(&server, &caller_thread, name, args).await {
                Ok(payload) => rpc_ok(id, tool_result(payload, false)),
                Err(msg) => rpc_ok(id, tool_result(json!({ "error": msg }), true)),
            }
        }
        other => rpc_err(id, -32601, format!("unknown method {other}")),
    }
}

async fn dispatch_tool(
    server: &Server,
    caller_thread: &str,
    name: &str,
    args: Value,
) -> Result<Value, String> {
    let e = &server.engine;
    match name {
        "thread_list" => {
            let project_id = args["project_id"].as_str();
            let parent_thread_id = args["parent_thread_id"].as_str();
            let include_archived = args["include_archived"].as_bool().unwrap_or(false);
            let limit = args["limit"].as_u64().unwrap_or(50) as usize;
            let threads = e
                .list_threads_in_domain(
                    caller_thread,
                    project_id,
                    parent_thread_id,
                    include_archived,
                    limit,
                )
                .map_err(|err| err.to_string())?;
            Ok(json!({ "threads": threads }))
        }
        "thread_search" => {
            let query = args["query"].as_str().unwrap_or("");
            let limit = args["limit"].as_u64().unwrap_or(20) as usize;
            let hits = e
                .search_threads_in_domain(caller_thread, query, limit)
                .map_err(|err| err.to_string())?;
            Ok(json!({ "threads": hits }))
        }
        "thread_read" => {
            let target = args["thread_id"].as_str().unwrap_or(caller_thread);
            let limit = args["limit"].as_u64().map(|n| n as usize);
            let view = args["view"].as_str().unwrap_or("raw");
            let mut detail = e
                .read_thread_for_agent(caller_thread, target)
                .map_err(|err| err.to_string())?;
            match view {
                "raw" => {
                    if let Some(lim) = limit
                        && detail.items.len() > lim
                    {
                        let start = detail.items.len() - lim;
                        detail.items.drain(..start);
                    }
                    serde_json::to_value(detail).map_err(|err| err.to_string())
                }
                "messages" | "activity" => {
                    let include_tools = view == "activity";
                    let mut entries: Vec<Value> = detail
                        .items
                        .iter()
                        .filter(|i| match i.kind {
                            nc_protocol::ItemKind::UserText
                            | nc_protocol::ItemKind::AssistantText => true,
                            nc_protocol::ItemKind::ToolCall => include_tools,
                            nc_protocol::ItemKind::Thinking => false,
                        })
                        .map(|i| match i.kind {
                            nc_protocol::ItemKind::UserText => json!({
                                "id": i.id,
                                "turn_id": i.turn_id,
                                "kind": "user",
                                "sender": i.sender,
                                "text": i.text,
                            }),
                            nc_protocol::ItemKind::AssistantText => json!({
                                "id": i.id,
                                "turn_id": i.turn_id,
                                "kind": "assistant",
                                "text": i.text,
                            }),
                            nc_protocol::ItemKind::ToolCall => json!({
                                "id": i.id,
                                "turn_id": i.turn_id,
                                "kind": "tool",
                                "tool": i.tool.as_ref().map(|t| &t.name),
                                "is_error": i.is_error,
                            }),
                            nc_protocol::ItemKind::Thinking => Value::Null,
                        })
                        .collect();
                    if let Some(lim) = limit
                        && entries.len() > lim
                    {
                        let start = entries.len() - lim;
                        entries.drain(..start);
                    }
                    Ok(json!({
                        "thread": {
                            "id": detail.thread.id,
                            "title": detail.thread.title,
                            "status": detail.thread.status,
                            "permission_mode": detail.thread.permission_mode,
                            "parent_thread_id": detail.thread.parent_thread_id,
                            "pending_requests": detail.thread.pending_requests,
                        },
                        "view": view,
                        "items": entries,
                    }))
                }
                other => Err(format!(
                    "unsupported thread_read view {other:?} (expected messages, activity, or raw)"
                )),
            }
        }
        "thread_send" => {
            let target = args["thread_id"]
                .as_str()
                .ok_or_else(|| "missing thread_id".to_owned())?;
            let message = args["message"]
                .as_str()
                .ok_or_else(|| "missing message".to_owned())?;
            let mode = args["mode"].as_str().unwrap_or("auto");
            let client_request_id = args["client_request_id"].as_str();
            let receipt = match args.get("notify_on_completion") {
                Some(Value::Bool(true)) if mode == "queue" => e.queue_review(
                    caller_thread,
                    target,
                    message,
                    client_request_id.unwrap_or_default(),
                ),
                Some(Value::Bool(true)) => {
                    return Err("notify_on_completion requires queue mode".into());
                }
                None | Some(Value::Bool(false)) => {
                    e.send_to_thread(caller_thread, target, message, mode, client_request_id)
                        .await
                }
                _ => return Err("notify_on_completion must be boolean".into()),
            }
            .map_err(|err| err.to_string())?;
            serde_json::to_value(receipt).map_err(|err| err.to_string())
        }
        "thread_set_title" => {
            let title = args["title"]
                .as_str()
                .ok_or_else(|| "missing title".to_owned())?;
            e.rename_thread(caller_thread, title)
                .map_err(|err| err.to_string())?;
            Ok(json!({ "thread_id": caller_thread, "title": title.trim() }))
        }
        "delegate_task" => {
            let task = args["task"]
                .as_str()
                .ok_or_else(|| "missing task".to_owned())?;
            let req = crate::engine::agent_tools::DelegateRequest {
                task,
                title: args["title"].as_str(),
                worktree: args["worktree"].as_bool().unwrap_or(false),
                permission_mode: args["permission_mode"].as_str(),
                provider: args["provider"].as_str(),
                account_id: args["account_id"].as_str(),
                model: args["model"].as_str(),
            };
            let (thread_id, turn_id) = e
                .delegate_child_thread_with(caller_thread, req)
                .await
                .map_err(|err| err.to_string())?;
            Ok(json!({ "thread_id": thread_id, "turn_id": turn_id }))
        }
        "task_status" => {
            let target = args["thread_id"]
                .as_str()
                .ok_or_else(|| "missing thread_id".to_owned())?;
            let status = e
                .task_status(caller_thread, target)
                .map_err(|err| err.to_string())?;
            serde_json::to_value(status).map_err(|err| err.to_string())
        }
        "task_cancel" => {
            let target = args["thread_id"]
                .as_str()
                .ok_or_else(|| "missing thread_id".to_owned())?;
            let cancelled = e
                .cancel_child_task(caller_thread, target)
                .await
                .map_err(|err| err.to_string())?;
            Ok(json!({ "thread_id": target, "cancelled": cancelled }))
        }
        "request_secret" => {
            let secret_name = args["name"]
                .as_str()
                .ok_or_else(|| "missing name".to_owned())?;
            let prompt = args["prompt"]
                .as_str()
                .ok_or_else(|| "missing prompt".to_owned())?;
            let timeout = args["timeout_secs"]
                .as_u64()
                .map(|s| Duration::from_secs(s.clamp(1, 600)))
                .unwrap_or(SECRET_TIMEOUT);
            let secret = e
                .request_secret(caller_thread, secret_name, prompt, timeout)
                .await
                .map_err(|err| err.to_string())?;
            Ok(json!({ "name": secret_name, "secret": secret }))
        }
        "provable_prove" => {
            let checks: Vec<String> = args["checks"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let target = args["target"].as_str();
            let timeout = args["timeout_secs"]
                .as_u64()
                .map(|s| Duration::from_secs(s.clamp(1, 600)))
                .unwrap_or(crate::provable_ops::APPROVAL_TIMEOUT);
            let res = e
                .run_provable_prove(caller_thread, &checks, target, timeout)
                .await
                .map_err(|err| err.to_string())?;
            serde_json::to_value(res).map_err(|err| err.to_string())
        }
        "provable_admission_status" | "provable_admission_cancel" => {
            let id = match args["task_id"].as_str() {
                Some(id) => id.to_owned(),
                None if name == "provable_admission_status" => {
                    let key = args["client_request_id"]
                        .as_str()
                        .ok_or("missing task_id or client_request_id")?;
                    e.with_store(|s| s.admission_for(caller_thread, key.trim()))
                        .map_err(|e| e.to_string())?
                        .ok_or("unknown admission request")?
                        .id
                }
                None => return Err("missing task_id".into()),
            };
            if name == "provable_admission_cancel" {
                return e
                    .admission_status(caller_thread, &id, true)
                    .map_err(|e| e.to_string());
            }
            let sample = match (
                args["run"].as_str(),
                args["check"].as_str(),
                args.get("after"),
            ) {
                (None, None, None) => None,
                (Some(run), Some(check), after) => Some((
                    run,
                    check,
                    match after {
                        Some(n) => n.as_u64().ok_or("after must be a nonnegative integer")?,
                        None => 0,
                    },
                )),
                _ => return Err("sampling requires both run and check".into()),
            };
            e.admission_progress(caller_thread, &id, sample)
                .await
                .map_err(|e| e.to_string())
        }
        "provable_admit" => {
            let target = args["target"]
                .as_str()
                .ok_or_else(|| "missing target".to_owned())?;
            let rev = args["rev"]
                .as_str()
                .ok_or_else(|| "missing rev (commit-pinned admission required)".to_owned())?;
            let wait_secs = args["wait_secs"].as_u64().map(|w| w.clamp(1, 3600) as u32);
            let timeout = args["timeout_secs"]
                .as_u64()
                .map(|s| Duration::from_secs(s.clamp(1, 600)))
                .unwrap_or(crate::provable_ops::APPROVAL_TIMEOUT);
            let res = e
                .run_provable_admit(
                    caller_thread,
                    target,
                    rev,
                    wait_secs,
                    args["client_request_id"]
                        .as_str()
                        .ok_or("missing client_request_id")?,
                    timeout,
                )
                .await
                .map_err(|err| err.to_string())?;
            serde_json::to_value(res).map_err(|err| err.to_string())
        }
        other => Err(format!("unknown tool {other}")),
    }
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "thread_list",
            "description": "List threads within the current authorization domain (optionally filtered by project_id or parent_thread_id).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_id": { "type": "string" },
                    "parent_thread_id": { "type": "string" },
                    "include_archived": { "type": "boolean" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 100 }
                }
            }
        },
        {
            "name": "thread_search",
            "description": "Search threads within the current authorization domain by title or message text.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50 }
                }
            }
        },
        {
            "name": "thread_read",
            "description": "Read a thread's turns and recent items (restricted to the current authorization domain). Use view='messages' or 'activity' for compact summaries, or 'raw' for full ThreadDetail.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "thread_id": { "type": "string" },
                    "view": { "type": "string", "enum": ["messages", "activity", "raw"] },
                    "limit": { "type": "integer", "minimum": 1 }
                }
            }
        },
        {
            "name": "thread_send",
            "description": "Send a server-stamped peer message to another thread within the same domain, directory reach, and permission bounds. Reuse client_request_id for retries. The receipt confirms durable intake, not provider execution. Check thread_read for the outcome.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "thread_id": { "type": "string" },
                    "message": { "type": "string" },
                    "mode": { "type": "string", "enum": ["auto", "queue", "steer"] },
                    "client_request_id": { "type": "string" },
                    "notify_on_completion": {"type":"boolean","description":"For an existing peer, use queue mode and a fresh client_request_id to receive one server-stamped result for this turn. Requires read and send. Linked children already notify their parent."}
                },
                "required": ["thread_id", "message"]
            }
        },
        {
            "name": "thread_set_title",
            "description": "Set the current thread's title.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "title": { "type": "string" }
                },
                "required": ["title"]
            }
        },
        {
            "name": "delegate_task",
            "description": "Start a linked child thread in the same project and authorization domain (optionally on another provider/account/model) with a permission mode that does not exceed the current thread's. Completion wakes the parent automatically.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task": { "type": "string" },
                    "title": { "type": "string" },
                    "worktree": { "type": "boolean" },
                    "permission_mode": { "type": "string", "enum": ["plan", "default", "acceptEdits", "auto", "bypassPermissions"] },
                    "provider": { "type": "string" },
                    "account_id": { "type": "string" },
                    "model": { "type": "string" }
                },
                "required": ["task"]
            }
        },
        {
            "name": "task_status",
            "description": "Check compact status, turn count, pending approvals, and latest summary of a thread in the current authorization domain.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "thread_id": { "type": "string" }
                },
                "required": ["thread_id"]
            }
        },
        {
            "name": "task_cancel",
            "description": "Cancel a delegated child thread owned by the current thread (unqueues pending messages and interrupts any active turn).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "thread_id": { "type": "string" }
                },
                "required": ["thread_id"]
            }
        },
        {
            "name": "request_secret",
            "description": "Prompt the user interactively for a secret; delivered in memory without persisting to the event log.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "prompt": { "type": "string" },
                    "timeout_secs": { "type": "integer", "minimum": 1, "maximum": 600 }
                },
                "required": ["name", "prompt"]
            }
        },
        {
            "name": "provable_prove",
            "description": "Run `provable prove` on the host with a clean host environment. Checks flake host/network/borrows declarations against the last admitted commit and requires human approval when declarations changed or no live scoped grant exists.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "checks": { "type": "array", "items": { "type": "string" } },
                    "target": { "type": "string" },
                    "timeout_secs": { "type": "integer", "minimum": 1, "maximum": 600 }
                }
            }
        },
        {
            "name": "provable_admit",
            "description": "Request approval for a commit-pinned background admission and return its task_id. Use a unique client_request_id and reuse it on retry. Continue working while the gate runs. A completion message will be queued. Unknown status never authorizes a retry.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string" },
                    "rev": { "type": "string" },
                    "client_request_id":{"type":"string","minLength":1,"maxLength":128},
                    "wait_secs": { "type": "integer", "minimum": 1, "maximum": 3600 },
                    "timeout_secs": { "type": "integer", "minimum": 1, "maximum": 600 }
                },
                "required": ["target", "rev","client_request_id"]
            }
        },
        {
            "name":"provable_admission_status",
            "description":"Read your task by task_id or recover a lost receipt with client_request_id. Read runs while active or result.runs after completion. Include a linked run ID and check name for a progress sample. Pass sample.next_after as after to resume. Samples do not establish publication.",
            "inputSchema":{"type":"object","properties":{"task_id":{"type":"string"},"client_request_id":{"type":"string"},"run":{"type":"string"},"check":{"type":"string"},"after":{"type":"integer","minimum":0}}}
        },
        {
            "name":"provable_admission_cancel",
            "description":"Ask your live admission process to stop. Publication may already have happened. Check final status.",
            "inputSchema":{"type":"object","properties":{"task_id":{"type":"string"}},"required":["task_id"]}
        }
    ])
}

/// Environment variable naming the `0600` JSON credentials file for `nix3code mcp-bridge`.
pub const BRIDGE_CREDS_ENV: &str = "NIX3CODE_MCP_CREDS";

/// Run-scoped credentials read by `nix3code mcp-bridge` (written with mode `0600` per run,
/// never passed on the command line).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BridgeCreds {
    /// Server address `host:port` (e.g. `127.0.0.1:7341`).
    pub addr: String,
    pub thread_id: String,
    pub token: String,
    /// 32-byte P-256 secret scalar, hex-encoded.
    pub key_hex: String,
}

/// Stdio-to-HTTP MCP bridge (`nix3code mcp-bridge`): reads newline-delimited JSON-RPC 2.0
/// frames from stdin, signs each with the run's ephemeral P-256 key and attenuated Biscuit
/// token, POSTs to `POST /v1/mcp`, and writes the JSON-RPC reply line to stdout.
pub async fn run_bridge() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use std::io::{BufRead, Write};

    let creds = bridge_credentials()?;
    let (line_tx, mut line_rx) = tokio::sync::mpsc::unbounded_channel::<std::io::Result<String>>();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            if line_tx.send(line).is_err() {
                break;
            }
        }
    });

    let mut stdout = std::io::stdout();
    while let Some(line) = line_rx.recv().await {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let body = trimmed.as_bytes();
        let (status, resp_bytes) = post(&creds, body).await?;
        if status == StatusCode::ACCEPTED || resp_bytes.is_empty() {
            continue;
        }
        if status != StatusCode::OK {
            let msg = String::from_utf8_lossy(&resp_bytes);
            let err_line = serde_json::to_string(&json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": -32000, "message": format!("HTTP {status}: {msg}") },
            }))?;
            stdout.write_all(err_line.as_bytes())?;
            stdout.write_all(b"\n")?;
            stdout.flush()?;
            continue;
        }
        stdout.write_all(&resp_bytes)?;
        if !resp_bytes.ends_with(b"\n") {
            stdout.write_all(b"\n")?;
        }
        stdout.flush()?;
    }
    Ok(())
}

type BridgeError = Box<dyn std::error::Error + Send + Sync>;

fn bridge_credentials() -> Result<BridgeCreds, BridgeError> {
    let path =
        std::env::var(BRIDGE_CREDS_ENV).map_err(|_| format!("{BRIDGE_CREDS_ENV} is not set"))?;
    let raw = std::fs::read_to_string(&path)?;
    let creds: BridgeCreds = serde_json::from_str(&raw)?;
    Ok(creds)
}

async fn post(creds: &BridgeCreds, body: &[u8]) -> Result<(StatusCode, Bytes), BridgeError> {
    use http_body_util::{BodyExt, Full};
    use hyper::Request;
    use hyper_util::rt::TokioIo;
    use tokio::net::TcpStream;

    let key_bytes = hex::decode(&creds.key_hex)?;
    let key = nc_trust::FileKey::from_bytes(&key_bytes).ok_or("invalid bridge P-256 key")?;

    let proof = nc_trust::prove(
        &key,
        Some(&creds.token),
        MCP_METHOD,
        MCP_PATH,
        body,
        unix_now(),
    )?;
    let stream = TcpStream::connect(&creds.addr).await?;
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let req = Request::builder()
        .method(MCP_METHOD)
        .uri(MCP_PATH)
        .header("host", &creds.addr)
        .header("content-type", "application/json")
        .header(header::TOKEN, &creds.token)
        .header(header::KEY, hex::encode(&proof.key))
        .header(header::TS, proof.ts.to_string())
        .header(header::NONCE, hex::encode(proof.nonce))
        .header(header::SIG, B64.encode(&proof.sig))
        .header(THREAD_HEADER, &creds.thread_id)
        .body(Full::new(Bytes::copy_from_slice(body)))?;
    let resp = sender.send_request(req).await?;
    let status = resp.status();
    let resp_bytes = resp.into_body().collect().await?.to_bytes();
    Ok((status, resp_bytes))
}

/// Emit NUL-delimited data only. The final empty record commits the update.
/// An interrupted bridge cannot authorize running with a partial environment.
pub async fn refresh_shell(last: bool) -> Result<(), BridgeError> {
    use std::io::Write;
    let creds = bridge_credentials()?;
    let body = serde_json::to_vec(
        &json!({"jsonrpc":"2.0","id":1,"method":"shell/refresh","params":{"last":last}}),
    )?;
    let (status, bytes) =
        tokio::time::timeout(Duration::from_secs(130), post(&creds, &body)).await??;
    if status != StatusCode::OK {
        return Err(format!("shell refresh refused ({status})").into());
    }
    let reply: Value = serde_json::from_slice(&bytes)?;
    if let Some(msg) = reply["error"]["message"].as_str() {
        return Err(msg.to_owned().into());
    }
    let vars: Vec<(String, String)> = serde_json::from_value(reply["result"].clone())?;
    if last {
        eprintln!(
            "nix3code: using the last successful shell for this command only. It may be stale."
        );
    }
    let mut out = std::io::stdout().lock();
    for (key, value) in vars {
        if !crate::devshell::is_valid_env_key(&key) || value.contains('\0') {
            return Err("invalid shell variable".into());
        }
        write!(out, "{key}={value}\0")?;
    }
    out.write_all(&[0])?;
    out.flush()?;
    Ok(())
}
