//! Local authenticated MCP (Model Context Protocol) JSON-RPC 2.0 endpoint (`POST /v1/mcp`).
//!
//! Uses nix3code's single trust model (`nc-trust`): every request carries a short-lived,
//! thread-attenuated Biscuit token (`AGENT_OPERATIONS`) and a fresh ECDSA P-256 possession
//! signature over `POST /v1/mcp` + the exact request body.

mod bridge;
mod provable;
mod threads;

use std::net::SocketAddr;
use std::sync::Arc;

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

pub use bridge::{BRIDGE_CREDS_ENV, BridgeCreds, refresh_shell, run_bridge};

use crate::listener::Server;

pub const MCP_PATH: &str = "/v1/mcp";
pub const MCP_METHOD: &str = "POST";
/// Header naming the caller's thread id; verified cryptographically against the Biscuit token's
/// `Restriction::Thread(...)` on every request.
pub const THREAD_HEADER: &str = "x-nc-thread";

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
            threads::operation_for(name)
                .or_else(|| provable::operation_for(name))
                .ok_or_else(|| format!("unknown MCP tool {name}"))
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
    let pinned_domain = match server.authorize_mcp_request(
        &token,
        &proof,
        MCP_METHOD,
        MCP_PATH,
        &body,
        &peer,
        &ops,
        unix_now(),
    ) {
        Ok(domain) => domain,
        Err(e) => return (StatusCode::UNAUTHORIZED, e.to_string()).into_response(),
    };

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
            match dispatch_tool(
                &server,
                &caller_thread,
                pinned_domain.as_deref(),
                name,
                args,
            )
            .await
            {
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
    pinned_domain: Option<&str>,
    name: &str,
    args: Value,
) -> Result<Value, String> {
    if let Some(res) = threads::dispatch(
        &server.engine,
        caller_thread,
        pinned_domain,
        name,
        args.clone(),
    )
    .await
    {
        return res;
    }
    if let Some(res) = provable::dispatch(&server.engine, caller_thread, name, args).await {
        return res;
    }
    Err(format!("unknown tool {name}"))
}

fn tool_definitions() -> Value {
    let mut defs = threads::definitions();
    defs.extend(provable::definitions());
    Value::Array(defs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn every_defined_tool_maps_to_a_unique_operation() {
        let defs = tool_definitions();
        let tools = defs.as_array().expect("tool definitions array");
        let mut names = HashSet::new();
        let mut ops = HashSet::new();
        for tool in tools {
            let name = tool["name"].as_str().expect("tool name");
            assert!(names.insert(name), "duplicate tool definition {name}");
            let op =
                mcp_operation_for("tools/call", &json!({ "name": name })).expect("tool operation");
            assert!(ops.insert(op), "duplicate MCP operation {op}");
            assert!(
                threads::operation_for(name).is_some() ^ provable::operation_for(name).is_some(),
                "tool {name} must belong to exactly one submodule"
            );
        }
        assert!(mcp_operation_for("tools/call", &json!({ "name": "nonexistent" })).is_err());
    }
}
